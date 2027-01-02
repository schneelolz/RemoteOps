//! M4 验收与全链路回归测试：
//! 1. 单二进制内嵌静态前端安全头（CSP / nosniff / DENY / no-referrer / Cache-Control）与精确 MIME；
//! 2. 路径穿越、URL 编码穿越、未知资源 404 与 `--web-dir` 正常覆盖 / 符号链接逃逸拦截；
//! 3. 脱敏 `GET /api/v1/capabilities`（401 鉴权、只读 vs 受控写、通知开关、绝不含 `full_access` 或内部密钥/地址）；
//! 4. 完整 M0→M4 V1 全链路端到端回归（SQLite + 附件 + 多模型池 + 背景库 + 签名 Webhook Outbox + SSE `Last-Event-ID` 断点续连 + 人工最终确认 + 全链路零泄露审计）。
#![allow(clippy::too_many_lines)]

mod common;

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use common::{
    MockOpenAiServer, SAMPLE_PNG_BYTES, ScriptedOpenAiTurn, TEST_API_TOKEN, TestServerHarness,
    collect_sse_frames, openai_finish_response, openai_tool_call_response,
};
use remoteops_ai::{AiClient, AiClientConfig, AiProtocol};
use remoteops_autopilot_core::{
    AutopilotEngine, CircuitBreakerLimits, Clock, CloseOutcome, ContextProvider, ContextScope,
    ContextSourceId, HumanResolutionConfirmation, ModelCapabilities, ModelDataScope,
    ModelProfileId, ModelProvider, Notifier, PermissionLevel, PolicyRuleSet, ReasoningEffort,
    SystemClock, TicketCatalog, TicketStatus, TicketStore, WaitingReason,
};
use remoteops_autopilot_notify::{
    DispatcherRuntime, HEADER_DELIVERY_ID, HEADER_SIGNATURE, HEADER_TIMESTAMP,
    NotificationDispatcher, OutboundSecurityPolicy, OutboxNotifier, verify_webhook_signature,
};
use remoteops_autopilot_remoteops::{
    AttachmentLoader, ModelPricing, RemoteOpsModelProvider, RemoteOpsModelProviderConfig,
};
use remoteops_autopilot_server::{
    AppState, BearerTokenAuth, CapabilitiesResponse, ContextRegistry, ContextSourceKind,
    ContextsCatalogResponse, DiskAttachmentStore, MarkdownContextProvider, ModelCatalogEntry,
    ModelsCatalogResponse, NotificationChannelConfig, NotificationChannelsCatalogResponse,
    NotificationsConfig, ServerConfig, TicketDetailResponse, TicketEnvelope,
    TicketNotificationsResponse, WEB_CSP_HEADER, WebAssets, build_router_with_web_assets,
};
use remoteops_autopilot_sqlite::{OutboxStatus, SqliteTicketStore};
use remoteops_autopilot_worker::{
    AutopilotWorker, BlockingTicketStoreAdapter, UnavailableRemoteExecutor, WorkerConfig,
    WorkerHandle, WorkerJoinHandle,
};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};

#[derive(Clone, Debug)]
struct CapturedWebhook {
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct MockWebhookReceiver {
    base_url: String,
    captured: Arc<Mutex<Vec<CapturedWebhook>>>,
    task: JoinHandle<()>,
}

impl MockWebhookReceiver {
    async fn start() -> Self {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind receiver");
        let addr = listener.local_addr().expect("local addr");
        let cap = Arc::clone(&captured);

        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let cap = Arc::clone(&cap);
                tokio::spawn(async move {
                    let Some(req) = read_raw_http_request(&mut stream).await else {
                        return;
                    };
                    cap.lock().expect("lock").push(req);
                    let resp =
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            captured,
            task,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    fn captured(&self) -> Vec<CapturedWebhook> {
        self.captured.lock().expect("lock").clone()
    }
}

impl Drop for MockWebhookReceiver {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_raw_http_request(stream: &mut tokio::net::TcpStream) -> Option<CapturedWebhook> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head.lines();
    let path = lines.next()?.split_whitespace().nth(1)?.to_owned();
    let mut headers = HashMap::new();
    let mut content_len: usize = 0;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_owned();
            if key == "content-length" {
                content_len = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }

    let mut body = buf[header_end..].to_vec();
    while body.len() < content_len {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_len);
    Some(CapturedWebhook {
        path,
        headers,
        body,
    })
}

fn assert_security_headers(
    headers: &reqwest::header::HeaderMap,
    expected_content_type: &str,
    expected_cache_control: &str,
) {
    assert_eq!(
        headers
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some(expected_content_type)
    );
    assert_eq!(
        headers
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok()),
        Some(WEB_CSP_HEADER)
    );
    assert_eq!(
        headers
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        headers.get("x-frame-options").and_then(|v| v.to_str().ok()),
        Some("DENY")
    );
    assert_eq!(
        headers.get("referrer-policy").and_then(|v| v.to_str().ok()),
        Some("no-referrer")
    );
    assert_eq!(
        headers
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some(expected_cache_control)
    );
}

struct M4HarnessOptions {
    relay_configured: bool,
    allow_controlled_writes: bool,
    notifications_cfg: NotificationsConfig,
    web_assets: WebAssets,
    alpha_base_url: String,
    beta_base_url: Option<String>,
}

struct M4Harness {
    base_url: String,
    db_path: PathBuf,
    client: reqwest::Client,
    worker_handle: WorkerHandle,
    _temp_dir: TempDir,
    server_task: JoinHandle<()>,
    worker_runtime: Option<WorkerJoinHandle>,
    dispatcher_runtime: Option<DispatcherRuntime>,
}

impl M4Harness {
    async fn start(opts: M4HarnessOptions) -> Self {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let db_path = temp_dir.path().join("autopilot-m4.sqlite3");
        let att_dir = temp_dir.path().join("attachments");

        let sqlite = Arc::new(SqliteTicketStore::open(&db_path).expect("open sqlite"));
        let adapter = Arc::new(BlockingTicketStoreAdapter::new(Arc::clone(&sqlite)));
        let store: Arc<dyn TicketStore> = Arc::clone(&adapter) as Arc<dyn TicketStore>;
        let catalog: Arc<dyn TicketCatalog> = Arc::clone(&adapter) as Arc<dyn TicketCatalog>;
        let attachments = Arc::new(DiskAttachmentStore::open(&att_dir).expect("open att"));
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);

        let (registry, mut dispatcher_cfg) = opts.notifications_cfg.build_registry_and_dispatcher(
            &clock,
            OutboundSecurityPolicy::allow_loopback_http_for_tests(),
        );
        dispatcher_cfg.retry_backoff_secs = vec![1];
        let registry = Arc::new(registry);
        let (outbox_notifier, wake_notify) = OutboxNotifier::new(
            Arc::clone(&sqlite),
            Arc::clone(&registry),
            Arc::clone(&clock),
        );
        let notifier: Option<Arc<dyn Notifier>> = Some(Arc::new(outbox_notifier));

        let engine = Arc::new(AutopilotEngine::new(
            Arc::clone(&store),
            Arc::new(UnavailableRemoteExecutor::new()),
            Arc::clone(&clock),
            notifier,
        ));

        let mut registered = HashSet::new();
        let mut model_catalog = Vec::new();

        let alpha_id = ModelProfileId::new("model-alpha").expect("alpha");
        let alpha_caps = ModelCapabilities {
            supports_vision: true,
            reasoning_efforts: vec![ReasoningEffort::Low, ReasoningEffort::Medium],
            context_window_tokens: 128_000,
            data_scope: ModelDataScope::PrivateCloud,
        };
        let alpha_pricing = ModelPricing {
            input_micros_per_million: 1_000_000,
            cached_input_micros_per_million: 250_000,
            cache_creation_input_micros_per_million: None,
            output_micros_per_million: 4_000_000,
        };
        let alpha_client = Arc::new(
            AiClient::new(AiClientConfig {
                base_url: opts.alpha_base_url,
                model: "alpha-vision-mock".to_owned(),
                bearer_token: "m".repeat(24),
                protocol: AiProtocol::Responses,
            })
            .expect("alpha client"),
        );
        engine.register_model(Arc::new(RemoteOpsModelProvider::new(
            alpha_client,
            RemoteOpsModelProviderConfig::new(alpha_id.clone(), alpha_caps.clone(), alpha_pricing),
            Arc::clone(&attachments) as Arc<dyn AttachmentLoader>,
        )) as Arc<dyn ModelProvider>);
        registered.insert(alpha_id.clone());
        model_catalog.push(ModelCatalogEntry {
            profile_id: alpha_id.clone(),
            model: "alpha-vision-mock".to_owned(),
            protocol: AiProtocol::Responses,
            capabilities: alpha_caps,
            pricing: alpha_pricing,
            is_default: true,
            default_reasoning_effort: Some(ReasoningEffort::Low),
        });

        if let Some(beta_url) = opts.beta_base_url {
            let beta_id = ModelProfileId::new("model-beta").expect("beta");
            let beta_caps = ModelCapabilities {
                supports_vision: true,
                reasoning_efforts: vec![ReasoningEffort::Low, ReasoningEffort::High],
                context_window_tokens: 200_000,
                data_scope: ModelDataScope::PrivateCloud,
            };
            let beta_pricing = ModelPricing {
                input_micros_per_million: 2_000_000,
                cached_input_micros_per_million: 500_000,
                cache_creation_input_micros_per_million: None,
                output_micros_per_million: 8_000_000,
            };
            let beta_client = Arc::new(
                AiClient::new(AiClientConfig {
                    base_url: beta_url,
                    model: "beta-pro-mock".to_owned(),
                    bearer_token: "n".repeat(24),
                    protocol: AiProtocol::Responses,
                })
                .expect("beta client"),
            );
            engine.register_model(Arc::new(RemoteOpsModelProvider::new(
                beta_client,
                RemoteOpsModelProviderConfig::new(beta_id.clone(), beta_caps.clone(), beta_pricing),
                Arc::clone(&attachments) as Arc<dyn AttachmentLoader>,
            )) as Arc<dyn ModelProvider>);
            registered.insert(beta_id.clone());
            model_catalog.push(ModelCatalogEntry {
                profile_id: beta_id,
                model: "beta-pro-mock".to_owned(),
                protocol: AiProtocol::Responses,
                capabilities: beta_caps,
                pricing: beta_pricing,
                is_default: false,
                default_reasoning_effort: None,
            });
        }

        let mut contexts = ContextRegistry::new();
        let global_id = ContextSourceId::new("global-rules").expect("g");
        let global_provider = Arc::new(MarkdownContextProvider::from_markdown(
            global_id.clone(),
            "全局基线",
            "全局只读基线",
            ContextScope::Global,
            Some(PolicyRuleSet {
                max_permission: PermissionLevel::ReadOnly,
                forbid_write_actions: true,
                forbid_gui_input: true,
                ..PolicyRuleSet::default()
            }),
            "# 全局规则\n优先使用只读诊断。",
        ));
        engine.register_context_provider(
            global_id,
            Arc::clone(&global_provider) as Arc<dyn ContextProvider>,
        );
        contexts.register_with_metadata(
            ContextSourceKind::Markdown,
            global_provider.descriptor().clone(),
            true,
            global_provider,
        );

        let proj_id = ContextSourceId::new("project-store").expect("p");
        let proj_provider = Arc::new(MarkdownContextProvider::from_markdown(
            proj_id.clone(),
            "门店终端",
            "门店收银与网络排障知识库",
            ContextScope::Project,
            None,
            "# 门店终端\n主进程监听 8080 端口，日志路径 /var/log/store.log。",
        ));
        engine.register_context_provider(
            proj_id,
            Arc::clone(&proj_provider) as Arc<dyn ContextProvider>,
        );
        contexts.register_with_metadata(
            ContextSourceKind::Markdown,
            proj_provider.descriptor().clone(),
            true,
            proj_provider,
        );

        let worker = AutopilotWorker::new(
            Arc::clone(&engine),
            Arc::clone(&store),
            Arc::clone(&catalog),
            WorkerConfig::default(),
        );
        let worker_handle = worker.handle();
        let _ = worker.run_startup_recovery().await.expect("recovery");
        let worker_runtime = worker.spawn();

        let dispatcher_runtime = NotificationDispatcher::new(
            Arc::clone(&sqlite),
            Arc::clone(&registry),
            Arc::clone(&clock),
            wake_notify,
            dispatcher_cfg,
        )
        .spawn();

        let state = AppState {
            engine,
            store,
            catalog,
            worker: worker_handle.clone(),
            attachments,
            contexts: Arc::new(contexts),
            clock,
            auth: BearerTokenAuth::from_token(TEST_API_TOKEN).expect("token"),
            default_model_profile_id: alpha_id,
            default_reasoning_effort: Some(ReasoningEffort::Low),
            registered_model_profiles: Arc::new(registered),
            model_catalog: Arc::new(model_catalog),
            server_global_rules: AppState::default_readonly_global_rules(),
            default_circuit_breaker_limits: CircuitBreakerLimits::new(20, 120_000, 10_000_000),
            relay_configured: opts.relay_configured,
            allow_controlled_writes: opts.allow_controlled_writes,
            notification_store: Some(sqlite),
            notification_registry: registry,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind http");
        let addr = listener.local_addr().expect("addr");
        let router = build_router_with_web_assets(state, opts.web_assets);
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        Self {
            base_url: format!("http://{addr}"),
            db_path,
            client: reqwest::Client::new(),
            worker_handle,
            _temp_dir: temp_dir,
            server_task,
            worker_runtime: Some(worker_runtime),
            dispatcher_runtime: Some(dispatcher_runtime),
        }
    }

    async fn wait_for_status(
        &self,
        ticket_id: &str,
        expected: TicketStatus,
    ) -> TicketDetailResponse {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let detail: TicketDetailResponse = self
                .client
                .get(format!("{}/api/v1/tickets/{ticket_id}", self.base_url))
                .header("Authorization", TestServerHarness::auth_header())
                .send()
                .await
                .expect("detail")
                .json()
                .await
                .expect("detail json");
            if detail.ticket.status == expected {
                return detail;
            }
            assert!(
                Instant::now() < deadline,
                "等待工单 {ticket_id} 到达 {expected:?} 超时，当前为 {:?}",
                detail.ticket.status
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }

    async fn wait_for_delivery_sent(&self, ticket_id: &str) -> TicketNotificationsResponse {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let resp: TicketNotificationsResponse = self
                .client
                .get(format!(
                    "{}/api/v1/tickets/{ticket_id}/notifications",
                    self.base_url
                ))
                .header("Authorization", TestServerHarness::auth_header())
                .send()
                .await
                .expect("notifs")
                .json()
                .await
                .expect("notifs json");
            if resp
                .deliveries
                .iter()
                .any(|d| d.status == OutboxStatus::Sent)
            {
                return resp;
            }
            assert!(
                Instant::now() < deadline,
                "等待工单 {ticket_id} Webhook 投递 Sent 超时，当前：{:?}",
                resp.deliveries
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }

    async fn shutdown(mut self) {
        self.server_task.abort();
        if let Some(rt) = self.worker_runtime.take() {
            rt.shutdown().await;
        }
        if let Some(drt) = self.dispatcher_runtime.take() {
            drt.shutdown().await;
        }
    }
}

impl Drop for M4Harness {
    fn drop(&mut self) {
        self.server_task.abort();
        self.worker_handle.shutdown();
    }
}

// ============================================================================
// 1. 内嵌静态资源、严格安全头、精确 MIME 与路径穿越拦截
// ============================================================================

#[tokio::test]
async fn m4_embedded_static_assets_security_headers_and_traversal_protection() {
    let openai = MockOpenAiServer::start(Vec::new()).await;
    let srv = M4Harness::start(M4HarnessOptions {
        relay_configured: false,
        allow_controlled_writes: false,
        notifications_cfg: NotificationsConfig::default(),
        web_assets: WebAssets::embedded(),
        alpha_base_url: openai.base_url.clone(),
        beta_base_url: None,
    })
    .await;

    // 1. HTML 入口：免鉴权 200 + text/html; charset=utf-8 + no-store + 全套安全头
    for path in ["/", "/index.html"] {
        let resp = srv
            .client
            .get(format!("{}{path}", srv.base_url))
            .send()
            .await
            .expect("get html");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_security_headers(resp.headers(), "text/html; charset=utf-8", "no-store");
        let body = resp.text().await.expect("html text");
        assert!(body.contains("RemoteOps Autopilot"));
        assert!(body.contains("/assets/app.js"));
    }

    // 2. 白名单 JS / CSS：精确 MIME + no-cache + 全套安全头
    let assets = [
        ("/assets/styles.css", "text/css; charset=utf-8"),
        ("/assets/api.js", "text/javascript; charset=utf-8"),
        ("/assets/sse.js", "text/javascript; charset=utf-8"),
        ("/assets/state.js", "text/javascript; charset=utf-8"),
        ("/assets/app.js", "text/javascript; charset=utf-8"),
    ];
    for (path, expected_mime) in assets {
        let resp = srv
            .client
            .get(format!("{}{path}", srv.base_url))
            .send()
            .await
            .expect("get asset");
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "asset {path} must return 200"
        );
        assert_security_headers(resp.headers(), expected_mime, "no-cache");
        assert_ne!(resp.text().await.expect("asset body"), "");
    }

    // 3. 路径穿越、URL 编码穿越与未知资源一律返回 404
    let blocked_paths = [
        "/assets/../../Cargo.toml",
        "/assets/%2e%2e/secret",
        "/assets/%2e%2e%2fCargo.toml",
        "/assets/unknown.js",
        "/assets/index.html",
        "/not-found-route",
    ];
    for path in blocked_paths {
        let resp = srv
            .client
            .get(format!("{}{path}", srv.base_url))
            .send()
            .await
            .expect("get blocked");
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "path {path} must return 404"
        );
    }

    // 4. 绝不劫持 /healthz 与 /api/v1/*
    let health = srv
        .client
        .get(format!("{}/healthz", srv.base_url))
        .send()
        .await
        .expect("healthz");
    assert_eq!(health.status(), StatusCode::OK);
    let health_json: Value = health.json().await.expect("health json");
    assert_eq!(health_json["status"], "ok");

    let unauth_caps = srv
        .client
        .get(format!("{}/api/v1/capabilities", srv.base_url))
        .send()
        .await
        .expect("unauth caps");
    assert_eq!(unauth_caps.status(), StatusCode::UNAUTHORIZED);

    srv.shutdown().await;
}

// ============================================================================
// 2. --web-dir 启动校验、正常覆盖与符号链接逃逸拦截
// ============================================================================

#[tokio::test]
async fn m4_web_dir_override_and_symlink_escape_blocked() {
    let temp = tempfile::tempdir().expect("tempdir");
    let missing_dir = temp.path().join("does-not-exist");
    assert!(WebAssets::from_dir(&missing_dir).is_err());

    let regular_file = temp.path().join("not-a-dir.txt");
    fs::write(&regular_file, "plain").expect("write");
    assert!(WebAssets::from_dir(&regular_file).is_err());

    // ServerConfig::validate_security_defaults 也必须拦截不存在的 web_dir
    let bad_cfg = ServerConfig {
        db_path: temp.path().join("db.sqlite3"),
        attachments_dir: temp.path().join("att"),
        listen_addr: "127.0.0.1:8787".to_owned(),
        allow_non_loopback: false,
        allow_controlled_writes: false,
        api_token: TEST_API_TOKEN.to_owned(),
        model: None,
        models: Vec::new(),
        default_model_profile_id: None,
        default_reasoning_effort: None,
        relay: None,
        context_sources: Vec::new(),
        notifications: NotificationsConfig::default(),
        web_dir: Some(missing_dir),
    };
    assert!(bad_cfg.validate_security_defaults().is_err());

    // 构建合法 --web-dir 目录
    let web_dir = temp.path().join("custom-web");
    let assets_dir = web_dir.join("assets");
    fs::create_dir_all(&assets_dir).expect("mkdir");
    fs::write(
        web_dir.join("index.html"),
        "<!doctype html><title>Custom Override</title>",
    )
    .expect("write index");
    fs::write(assets_dir.join("styles.css"), "body { margin: 0; }").expect("write css");

    // 目录外敏感文件 + 尝试通过符号链接把 assets/app.js 指向目录外
    let outside_secret = temp.path().join("outside-secret.txt");
    fs::write(&outside_secret, "TOP_SECRET_OUTSIDE_WEB_ROOT").expect("write secret");
    let escaped_link = assets_dir.join("app.js");

    #[cfg(unix)]
    let symlink_created = {
        std::os::unix::fs::symlink(&outside_secret, &escaped_link).expect("unix symlink");
        true
    };
    #[cfg(windows)]
    let symlink_created = match std::os::windows::fs::symlink_file(&outside_secret, &escaped_link) {
        Ok(()) => true,
        Err(err)
            if err.kind() == std::io::ErrorKind::PermissionDenied
                || err.raw_os_error() == Some(1314) =>
        {
            false
        }
        Err(err) => panic!("unexpected symlink_file error: {err}"),
    };

    let openai = MockOpenAiServer::start(Vec::new()).await;
    let web_assets = WebAssets::from_dir(&web_dir).expect("valid web_dir");
    let srv = M4Harness::start(M4HarnessOptions {
        relay_configured: false,
        allow_controlled_writes: false,
        notifications_cfg: NotificationsConfig::default(),
        web_assets,
        alpha_base_url: openai.base_url.clone(),
        beta_base_url: None,
    })
    .await;

    // 正常覆盖生效且依然带全套安全头
    let idx = srv
        .client
        .get(format!("{}/", srv.base_url))
        .send()
        .await
        .expect("get override index");
    assert_eq!(idx.status(), StatusCode::OK);
    assert_security_headers(idx.headers(), "text/html; charset=utf-8", "no-store");
    assert!(idx.text().await.expect("text").contains("Custom Override"));

    let css = srv
        .client
        .get(format!("{}/assets/styles.css", srv.base_url))
        .send()
        .await
        .expect("get override css");
    assert_eq!(css.status(), StatusCode::OK);
    assert_security_headers(css.headers(), "text/css; charset=utf-8", "no-cache");

    // 符号链接逃逸必须被 canonicalize + starts_with 拦截返回 404
    if symlink_created {
        let escaped = srv
            .client
            .get(format!("{}/assets/app.js", srv.base_url))
            .send()
            .await
            .expect("get symlink escape");
        assert_eq!(escaped.status(), StatusCode::NOT_FOUND);
        let body = escaped.text().await.expect("body");
        assert!(!body.contains("TOP_SECRET_OUTSIDE_WEB_ROOT"));
    }

    srv.shutdown().await;

    // Windows 无管理员符号链接权限时，进一步使用无需提权的 NTFS 目录联接（Junction）验证真实链接逃逸拦截
    #[cfg(windows)]
    if !symlink_created {
        let outside_dir = temp.path().join("outside-assets");
        fs::create_dir_all(&outside_dir).expect("mkdir outside");
        fs::write(outside_dir.join("app.js"), "TOP_SECRET_OUTSIDE_WEB_ROOT")
            .expect("write outside app.js");
        let junction_web = temp.path().join("junction-web");
        fs::create_dir_all(&junction_web).expect("mkdir junction-web");
        fs::write(
            junction_web.join("index.html"),
            "<!doctype html><title>Junction Test</title>",
        )
        .expect("write index");
        let junction_assets = junction_web.join("assets");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction_assets)
            .arg(&outside_dir)
            .status()
            .expect("mklink junction");
        assert!(
            status.success(),
            "mklink /J should succeed without elevation"
        );

        let j_srv = M4Harness::start(M4HarnessOptions {
            relay_configured: false,
            allow_controlled_writes: false,
            notifications_cfg: NotificationsConfig::default(),
            web_assets: WebAssets::from_dir(&junction_web).expect("junction web_dir"),
            alpha_base_url: openai.base_url.clone(),
            beta_base_url: None,
        })
        .await;
        let escaped = j_srv
            .client
            .get(format!("{}/assets/app.js", j_srv.base_url))
            .send()
            .await
            .expect("get junction escape");
        assert_eq!(escaped.status(), StatusCode::NOT_FOUND);
        let body = escaped.text().await.expect("body");
        assert!(!body.contains("TOP_SECRET_OUTSIDE_WEB_ROOT"));
        j_srv.shutdown().await;
    }
}

// ============================================================================
// 3. GET /api/v1/capabilities 鉴权、模式映射与严禁泄露测试
// ============================================================================

#[tokio::test]
async fn m4_capabilities_endpoint_reflects_modes_and_never_exposes_secrets_or_full_access() {
    let openai = MockOpenAiServer::start(Vec::new()).await;
    let webhook_secret = "s".repeat(32);

    // 场景 A：默认只读 + 离线 + 仅有禁用通知通道 -> notifications_configured == false
    let readonly_srv = M4Harness::start(M4HarnessOptions {
        relay_configured: false,
        allow_controlled_writes: false,
        notifications_cfg: NotificationsConfig {
            channels: vec![NotificationChannelConfig::Webhook {
                id: "disabled-hook".to_owned(),
                display_name: "Disabled".to_owned(),
                enabled: false,
                default_enabled: false,
                url: "http://127.0.0.1:9999/hook".to_owned(),
                signing_secret: webhook_secret.clone(),
            }],
            ..NotificationsConfig::default()
        },
        web_assets: WebAssets::embedded(),
        alpha_base_url: openai.base_url.clone(),
        beta_base_url: None,
    })
    .await;

    assert_eq!(
        readonly_srv
            .client
            .get(format!("{}/api/v1/capabilities", readonly_srv.base_url))
            .send()
            .await
            .expect("no auth")
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let readonly_resp = readonly_srv
        .client
        .get(format!("{}/api/v1/capabilities", readonly_srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .send()
        .await
        .expect("caps ro");
    assert_eq!(readonly_resp.status(), StatusCode::OK);
    let readonly_text = readonly_resp.text().await.expect("ro text");
    assert!(!readonly_text.contains("full_access"));
    assert!(!readonly_text.contains(&webhook_secret));
    assert!(!readonly_text.contains("127.0.0.1:9999"));
    let readonly_caps: CapabilitiesResponse =
        serde_json::from_str(&readonly_text).expect("parse caps ro");
    assert!(!readonly_caps.relay_configured);
    assert!(!readonly_caps.allow_controlled_writes);
    assert_eq!(
        readonly_caps.allowed_permission_levels,
        vec![PermissionLevel::ReadOnly]
    );
    assert!(!readonly_caps.notifications_configured);
    assert_eq!(readonly_caps.max_attachments, 5);
    assert_eq!(readonly_caps.max_attachment_bytes, 10 * 1024 * 1024);
    assert_eq!(readonly_caps.max_candidate_context_sources, 10);
    readonly_srv.shutdown().await;

    // 场景 B：开启受控写 + Relay 已配置 + 存在启用通知通道 -> 仅允许 [read_only, external_approval]
    let controlled_srv = M4Harness::start(M4HarnessOptions {
        relay_configured: true,
        allow_controlled_writes: true,
        notifications_cfg: NotificationsConfig {
            channels: vec![NotificationChannelConfig::Webhook {
                id: "ops-hook".to_owned(),
                display_name: "Ops Hook".to_owned(),
                enabled: true,
                default_enabled: false,
                url: "http://127.0.0.1:9998/hook".to_owned(),
                signing_secret: webhook_secret.clone(),
            }],
            ..NotificationsConfig::default()
        },
        web_assets: WebAssets::embedded(),
        alpha_base_url: openai.base_url.clone(),
        beta_base_url: None,
    })
    .await;

    let controlled_text = controlled_srv
        .client
        .get(format!("{}/api/v1/capabilities", controlled_srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .send()
        .await
        .expect("caps rw")
        .text()
        .await
        .expect("rw text");
    for forbidden in [
        "full_access",
        webhook_secret.as_str(),
        "127.0.0.1:9998",
        TEST_API_TOKEN,
        "autopilot-m4.sqlite3",
    ] {
        assert!(
            !controlled_text.contains(forbidden),
            "capabilities 泄露 {forbidden}"
        );
    }
    let controlled_caps: CapabilitiesResponse =
        serde_json::from_str(&controlled_text).expect("parse caps rw");
    assert!(controlled_caps.relay_configured);
    assert!(controlled_caps.allow_controlled_writes);
    assert_eq!(
        controlled_caps.allowed_permission_levels,
        vec![PermissionLevel::ReadOnly, PermissionLevel::ExternalApproval]
    );
    assert!(controlled_caps.notifications_configured);
    controlled_srv.shutdown().await;
}

// ============================================================================
// 4. 完整 M0→M4 V1 全链路端到端回归剧本 + 零泄露审计
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m4_full_v1_end_to_end_regression_and_zero_leak_audit() {
    let receiver = MockWebhookReceiver::start().await;
    let webhook_secret = "w".repeat(32);
    let webhook_url = receiver.url("/v1-regression-hook");

    let alpha_ai = MockOpenAiServer::start(vec![ScriptedOpenAiTurn::immediate(
        openai_tool_call_response(
            Some("已查看截图，请补充最近一次重启时间"),
            "call-need-info-1",
            "request_user_info",
            &json!({ "prompt": "请补充门店收银进程最近重启时间" }).to_string(),
        ),
    )])
    .await;

    let beta_ai =
        MockOpenAiServer::start(vec![ScriptedOpenAiTurn::immediate(openai_finish_response(
            "call-finish-beta-2",
            "diagnosed",
            "切换高配模型 beta 后结合门店背景与截图定位为 8080 端口冲突",
        ))])
        .await;

    let srv = M4Harness::start(M4HarnessOptions {
        relay_configured: false,
        allow_controlled_writes: false,
        notifications_cfg: NotificationsConfig {
            channels: vec![NotificationChannelConfig::Webhook {
                id: "ops-hook".to_owned(),
                display_name: "Ops Regression Hook".to_owned(),
                enabled: true,
                default_enabled: false,
                url: webhook_url.clone(),
                signing_secret: webhook_secret.clone(),
            }],
            poll_interval_ms: Some(100),
            ..NotificationsConfig::default()
        },
        web_assets: WebAssets::embedded(),
        alpha_base_url: alpha_ai.base_url.clone(),
        beta_base_url: Some(beta_ai.base_url.clone()),
    })
    .await;

    // Step 1: 读取 Web 首页安全头
    let home = srv
        .client
        .get(format!("{}/", srv.base_url))
        .send()
        .await
        .expect("home");
    assert_eq!(home.status(), StatusCode::OK);
    assert_security_headers(home.headers(), "text/html; charset=utf-8", "no-store");

    // Step 2: 查询 /capabilities, /models, /contexts, /notification-channels
    let caps: CapabilitiesResponse = srv
        .client
        .get(format!("{}/api/v1/capabilities", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .send()
        .await
        .expect("caps")
        .json()
        .await
        .expect("caps json");
    assert!(caps.notifications_configured);
    assert_eq!(
        caps.allowed_permission_levels,
        vec![PermissionLevel::ReadOnly]
    );

    let models: ModelsCatalogResponse = srv
        .client
        .get(format!("{}/api/v1/models", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .send()
        .await
        .expect("models")
        .json()
        .await
        .expect("models json");
    assert_eq!(models.models.len(), 2);

    let contexts: ContextsCatalogResponse = srv
        .client
        .get(format!("{}/api/v1/contexts", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .send()
        .await
        .expect("contexts")
        .json()
        .await
        .expect("contexts json");
    assert!(
        contexts
            .contexts
            .iter()
            .any(|c| c.source_id.as_str() == "project-store")
    );

    let channels_text = srv
        .client
        .get(format!("{}/api/v1/notification-channels", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .send()
        .await
        .expect("channels")
        .text()
        .await
        .expect("channels text");
    assert!(!channels_text.contains(&webhook_secret));
    assert!(!channels_text.contains(&webhook_url));
    let channels: NotificationChannelsCatalogResponse =
        serde_json::from_str(&channels_text).expect("channels json");
    assert_eq!(channels.channels.len(), 1);
    assert_eq!(channels.channels[0].id, "ops-hook");

    // Step 3: 上传 PNG 截图
    let att_resp = srv
        .client
        .post(format!("{}/api/v1/attachments", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .header("Content-Type", "image/png")
        .body(SAMPLE_PNG_BYTES.to_vec())
        .send()
        .await
        .expect("upload png");
    assert_eq!(att_resp.status(), StatusCode::CREATED);
    let att_json: Value = att_resp.json().await.expect("att json");
    let att_id = att_json["id"].as_str().expect("att id").to_owned();

    // Step 4: 建单并订阅 ops-hook Webhook
    let create_resp = srv
        .client
        .post(format!("{}/api/v1/tickets", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({
            "prompt": "门店收银端启动异常，已附报错截图",
            "attachment_ids": [att_id],
            "selected_context_sources": ["project-store"],
            "model_profile_id": "model-alpha",
            "reasoning_effort": "low",
            "requested_permission": "read_only",
            "notify_channels": ["ops-hook"]
        }))
        .send()
        .await
        .expect("create ticket");
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let created: TicketEnvelope = create_resp.json().await.expect("ticket json");
    let tid = created.ticket.ticket_id.to_string();

    // Step 5: 等待命中 NeedInfo 并验证收到合法 HMAC-SHA256 签名 Webhook
    let waiting_detail = srv
        .wait_for_status(&tid, TicketStatus::Waiting(WaitingReason::NeedInfo))
        .await;
    let waiting_seq = waiting_detail.ticket.last_event_seq.value();
    assert!(waiting_seq >= 2);

    let notif_status = srv.wait_for_delivery_sent(&tid).await;
    assert_eq!(notif_status.deliveries[0].channel, "ops-hook");
    let hooks = receiver.captured();
    assert!(!hooks.is_empty());
    assert_eq!(hooks[0].path, "/v1-regression-hook");
    let did = hooks[0]
        .headers
        .get(&HEADER_DELIVERY_ID.to_ascii_lowercase())
        .expect("delivery id");
    let ts: i64 = hooks[0]
        .headers
        .get(&HEADER_TIMESTAMP.to_ascii_lowercase())
        .expect("ts")
        .parse()
        .expect("ts i64");
    let sig = hooks[0]
        .headers
        .get(&HEADER_SIGNATURE.to_ascii_lowercase())
        .expect("sig");
    assert!(verify_webhook_signature(
        &webhook_secret,
        ts,
        did,
        &hooks[0].body,
        sig
    ));

    // Step 6: 首段 SSE 拉取至当前 NeedInfo 事件，模拟断线记录 Last-Event-ID
    let first_frames = collect_sse_frames(
        &srv.client,
        &srv.base_url,
        TEST_API_TOKEN,
        &tid,
        None,
        Some(usize::try_from(waiting_seq).expect("seq usize")),
    )
    .await;
    assert!(!first_frames.is_empty());
    let resume_cursor = first_frames.last().expect("last frame").id;
    assert_eq!(resume_cursor, waiting_seq);

    // Step 7: 中途切换模型至 model-beta，并提交用户回复恢复执行
    let switch_resp = srv
        .client
        .post(format!("{}/api/v1/tickets/{tid}/model", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({
            "model_profile_id": "model-beta",
            "reasoning_effort": "high"
        }))
        .send()
        .await
        .expect("switch model");
    assert_eq!(switch_resp.status(), StatusCode::OK);

    let reply_resp = srv
        .client
        .post(format!("{}/api/v1/tickets/{tid}/reply", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "text": "约 10 分钟前做过服务重启，8080 端口报错" }))
        .send()
        .await
        .expect("reply");
    assert_eq!(reply_resp.status(), StatusCode::OK);

    // Step 8: 携带 Last-Event-ID 断点续连 SSE 直到 Diagnosed 自然结束，核验无重复/无遗漏
    let resumed_frames = collect_sse_frames(
        &srv.client,
        &srv.base_url,
        TEST_API_TOKEN,
        &tid,
        Some(resume_cursor),
        None,
    )
    .await;
    assert!(!resumed_frames.is_empty());
    assert!(
        resumed_frames.iter().all(|f| f.id > resume_cursor),
        "Last-Event-ID 断点续连绝不应重复推送旧事件"
    );
    assert!(
        resumed_frames
            .iter()
            .any(|f| f.event_type == "model_switched")
    );
    assert!(
        resumed_frames
            .iter()
            .any(|f| f.event_type == "user_message")
    );

    let diagnosed_detail = srv
        .wait_for_status(&tid, TicketStatus::Closed(CloseOutcome::Diagnosed))
        .await;
    assert_eq!(
        diagnosed_detail
            .checkpoint
            .as_ref()
            .and_then(|cp| cp.active_model_profile.as_ref())
            .map(ModelProfileId::as_str),
        Some("model-beta")
    );

    // Step 9: 人工最终确认已解决
    let confirm_resp = srv
        .client
        .post(format!("{}/api/v1/tickets/{tid}/confirm", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({
            "confirmation": "confirmed_resolved",
            "note": "现场排查确认 8080 端口冲突已清理"
        }))
        .send()
        .await
        .expect("confirm");
    assert_eq!(confirm_resp.status(), StatusCode::OK);
    let confirmed: TicketEnvelope = confirm_resp.json().await.expect("confirm json");
    assert_eq!(
        confirmed.ticket.human_confirmation,
        HumanResolutionConfirmation::ConfirmedResolved
    );

    // Step 10: 全链路零密钥/零敏感数据泄露审计（HTTP 详情 + SSE + Webhook + SQLite 磁盘文件）
    let final_detail_text = srv
        .client
        .get(format!("{}/api/v1/tickets/{tid}", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .send()
        .await
        .expect("final detail")
        .text()
        .await
        .expect("detail text");
    let sqlite_bytes = fs::read(&srv.db_path).expect("read sqlite");
    let sqlite_lossy = String::from_utf8_lossy(&sqlite_bytes);
    let alpha_key = "m".repeat(24);
    let beta_key = "n".repeat(24);

    for secret in [
        TEST_API_TOKEN,
        alpha_key.as_str(),
        beta_key.as_str(),
        webhook_secret.as_str(),
        webhook_url.as_str(),
        "AUTOPILOT_M2B_E2E_UNIQUE_PNG_SCREENSHOT_PAYLOAD_BYTES_2027",
    ] {
        assert!(!final_detail_text.contains(secret), "详情泄露敏感项");
        assert!(!sqlite_lossy.contains(secret), "SQLite 泄露敏感项");
        for frame in first_frames.iter().chain(resumed_frames.iter()) {
            assert!(!frame.raw_data.contains(secret), "SSE 帧泄露敏感项");
        }
        for hook in &hooks {
            let body_str = String::from_utf8_lossy(&hook.body);
            assert!(!body_str.contains(secret), "Webhook 载荷泄露敏感项");
        }
    }

    srv.shutdown().await;
}
