//! M3-C 端到端离线测试：可选外部推送、`notification_outbox`、策略持久化、动态订阅与全链路零泄露审计。

mod common;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::http::StatusCode;
use common::{
    MockOpenAiServer, ScriptedOpenAiTurn, TEST_API_TOKEN, TestServerHarness,
    openai_finish_response, openai_tool_call_response,
};
use remoteops_ai::{AiClient, AiClientConfig, AiProtocol};
use remoteops_autopilot_core::{
    AutopilotEngine, CircuitBreakerLimits, Clock, CloseOutcome, ModelCapabilities, ModelDataScope,
    ModelProfileId, ModelProvider, Notifier, ReasoningEffort, SystemClock, TicketCatalog,
    TicketStatus, TicketStore, WaitingReason,
};
use remoteops_autopilot_notify::{
    DispatcherRuntime, HEADER_DELIVERY_ID, HEADER_SIGNATURE, HEADER_TIMESTAMP,
    NotificationDispatcher, NotificationRegistry, OutboundSecurityPolicy, OutboxNotifier,
    verify_webhook_signature,
};
use remoteops_autopilot_remoteops::{
    AttachmentLoader, ModelPricing, RemoteOpsModelProvider, RemoteOpsModelProviderConfig,
};
use remoteops_autopilot_server::{
    AppState, BearerTokenAuth, ContextRegistry, DiskAttachmentStore, ModelCatalogEntry,
    NotificationChannelConfig, NotificationChannelsCatalogResponse, NotificationsConfig,
    TicketDetailResponse, TicketEnvelope, TicketNotificationPolicyResponse,
    TicketNotificationsResponse, build_router,
};
use remoteops_autopilot_sqlite::{OutboxStatus, SqliteTicketStore};
use remoteops_autopilot_worker::{
    AutopilotWorker, BlockingTicketStoreAdapter, UnavailableRemoteExecutor, WorkerConfig,
    WorkerHandle, WorkerJoinHandle,
};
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

#[derive(Clone)]
enum MockReceiverAction {
    Status(u16),
    DelayedStatus { delay: Duration, status: u16 },
}

struct MockReceiverServer {
    base_url: String,
    captured: Arc<Mutex<Vec<CapturedWebhook>>>,
    task: JoinHandle<()>,
}

impl MockReceiverServer {
    async fn start(actions: Vec<MockReceiverAction>) -> Self {
        let queue = Arc::new(Mutex::new(VecDeque::from(actions)));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind receiver");
        let addr = listener.local_addr().expect("local addr");

        let q = Arc::clone(&queue);
        let cap = Arc::clone(&captured);
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let q = Arc::clone(&q);
                let cap = Arc::clone(&cap);
                tokio::spawn(async move {
                    let Some(req) = read_raw_http_request(&mut stream).await else {
                        return;
                    };
                    cap.lock().expect("lock").push(req);
                    let action = q
                        .lock()
                        .expect("lock")
                        .pop_front()
                        .unwrap_or(MockReceiverAction::Status(200));
                    let code = match action {
                        MockReceiverAction::Status(c) => c,
                        MockReceiverAction::DelayedStatus { delay, status } => {
                            tokio::time::sleep(delay).await;
                            status
                        }
                    };
                    let resp = format!(
                        "HTTP/1.1 {code} OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                    );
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

impl Drop for MockReceiverServer {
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

fn openai_request_info_response(call_id: &str, question: &str) -> Value {
    let args = json!({ "question": question }).to_string();
    openai_tool_call_response(None, call_id, "request_user_info", &args)
}

struct M3cHarness {
    base_url: String,
    db_path: PathBuf,
    client: reqwest::Client,
    worker_handle: WorkerHandle,
    _temp_dir: Option<TempDir>,
    server_task: JoinHandle<()>,
    worker_runtime: Option<WorkerJoinHandle>,
    dispatcher_runtime: Option<DispatcherRuntime>,
}

impl M3cHarness {
    #[allow(clippy::too_many_lines)]
    async fn start(
        dir_override: Option<(&Path, &Path)>,
        openai_base_url: String,
        notifications_cfg: NotificationsConfig,
        policy: OutboundSecurityPolicy,
        dispatcher_backoff_secs: Vec<u64>,
    ) -> Self {
        let (temp_dir, db_path, att_dir) = if let Some((db, att)) = dir_override {
            (None, db.to_path_buf(), att.to_path_buf())
        } else {
            let td = tempfile::tempdir().expect("tempdir");
            let db = td.path().join("m3c.sqlite3");
            let att = td.path().join("attachments");
            (Some(td), db, att)
        };

        let sqlite = Arc::new(SqliteTicketStore::open(&db_path).expect("open sqlite"));
        let adapter = Arc::new(BlockingTicketStoreAdapter::new(Arc::clone(&sqlite)));
        let store = Arc::clone(&adapter) as Arc<dyn TicketStore>;
        let catalog = Arc::clone(&adapter) as Arc<dyn TicketCatalog>;
        let attachments = Arc::new(DiskAttachmentStore::open(&att_dir).expect("open att"));
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);

        let (registry, mut dispatcher_cfg) =
            notifications_cfg.build_registry_and_dispatcher(&clock, policy);
        if !dispatcher_backoff_secs.is_empty() {
            dispatcher_cfg.retry_backoff_secs = dispatcher_backoff_secs;
        }
        let registry: Arc<NotificationRegistry> = Arc::new(registry);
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

        let profile_id = ModelProfileId::new("m3c-model").expect("profile");
        let ai_client = Arc::new(
            AiClient::new(AiClientConfig {
                base_url: openai_base_url,
                model: "gpt-4.1-m3c-mock".to_owned(),
                bearer_token: "m".repeat(24),
                protocol: AiProtocol::Responses,
            })
            .expect("ai client"),
        );
        let capabilities = ModelCapabilities {
            supports_vision: true,
            reasoning_efforts: vec![ReasoningEffort::Low],
            context_window_tokens: 64_000,
            data_scope: ModelDataScope::PrivateCloud,
        };
        let pricing = ModelPricing::default();
        let provider = Arc::new(RemoteOpsModelProvider::new(
            ai_client,
            RemoteOpsModelProviderConfig::new(profile_id.clone(), capabilities.clone(), pricing),
            Arc::clone(&attachments) as Arc<dyn AttachmentLoader>,
        ));
        engine.register_model(provider as Arc<dyn ModelProvider>);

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

        let mut registered = HashSet::new();
        registered.insert(profile_id.clone());
        let model_entry = ModelCatalogEntry {
            profile_id: profile_id.clone(),
            model: "gpt-4.1-m3c-mock".to_owned(),
            protocol: AiProtocol::Responses,
            capabilities,
            pricing,
            is_default: true,
            default_reasoning_effort: None,
        };

        let state = AppState {
            engine,
            store,
            catalog,
            worker: worker_handle.clone(),
            attachments,
            contexts: Arc::new(ContextRegistry::new()),
            clock,
            auth: BearerTokenAuth::from_token(TEST_API_TOKEN).expect("token"),
            default_model_profile_id: profile_id,
            default_reasoning_effort: None,
            registered_model_profiles: Arc::new(registered),
            model_catalog: Arc::new(vec![model_entry]),
            server_global_rules: AppState::default_readonly_global_rules(),
            default_circuit_breaker_limits: CircuitBreakerLimits::new(20, 120_000, 10_000_000),
            relay_configured: false,
            allow_controlled_writes: false,
            notification_store: Some(sqlite),
            notification_registry: registry,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind http");
        let addr = listener.local_addr().expect("addr");
        let router = build_router(state);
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

    async fn create_ticket(&self, body: Value) -> reqwest::Response {
        self.client
            .post(format!("{}/api/v1/tickets", self.base_url))
            .header("Authorization", TestServerHarness::auth_header())
            .json(&body)
            .send()
            .await
            .expect("create ticket")
    }

    async fn get_notifications(&self, ticket_id: &str) -> reqwest::Response {
        self.client
            .get(format!(
                "{}/api/v1/tickets/{ticket_id}/notifications",
                self.base_url
            ))
            .header("Authorization", TestServerHarness::auth_header())
            .send()
            .await
            .expect("get notifications")
    }

    async fn patch_notifications(&self, ticket_id: &str, body: Value) -> reqwest::Response {
        self.client
            .patch(format!(
                "{}/api/v1/tickets/{ticket_id}/notifications",
                self.base_url
            ))
            .header("Authorization", TestServerHarness::auth_header())
            .json(&body)
            .send()
            .await
            .expect("patch notifications")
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

    async fn wait_for_delivery_status(
        &self,
        ticket_id: &str,
        expected_status: OutboxStatus,
        min_count: usize,
    ) -> TicketNotificationsResponse {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let resp: TicketNotificationsResponse = self
                .get_notifications(ticket_id)
                .await
                .json()
                .await
                .expect("notifs json");
            let matched = resp
                .deliveries
                .iter()
                .filter(|d| d.status == expected_status)
                .count();
            if matched >= min_count {
                return resp;
            }
            assert!(
                Instant::now() < deadline,
                "等待工单 {ticket_id} 通知达到 {expected_status:?} (x{min_count}) 超时，当前：{:?}",
                resp.deliveries
            );
            tokio::time::sleep(Duration::from_millis(40)).await;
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

impl Drop for M3cHarness {
    fn drop(&mut self) {
        self.server_task.abort();
        self.worker_handle.shutdown();
    }
}

// ============================================================================
// 1. 默认静默：未配置/未订阅时零入队、零外发
// ============================================================================

#[tokio::test]
async fn default_silent_enqueues_nothing_and_makes_zero_outbound_requests() {
    let receiver = MockReceiverServer::start(Vec::new()).await;
    let openai = MockOpenAiServer::start(vec![ScriptedOpenAiTurn::immediate(
        openai_finish_response("c1", "diagnosed", "诊断完成"),
    )])
    .await;

    let notifications = NotificationsConfig {
        channels: vec![NotificationChannelConfig::Webhook {
            id: "ops-hook".to_owned(),
            display_name: "Ops".to_owned(),
            enabled: true,
            default_enabled: false,
            url: receiver.url("/hook"),
            signing_secret: "s".repeat(32),
        }],
        poll_interval_ms: Some(100),
        ..NotificationsConfig::default()
    };

    let harness = M3cHarness::start(
        None,
        openai.base_url.clone(),
        notifications,
        OutboundSecurityPolicy::allow_loopback_http_for_tests(),
        vec![1],
    )
    .await;

    let created: TicketEnvelope = harness
        .create_ticket(json!({ "prompt": "静默排查服务状态" }))
        .await
        .json()
        .await
        .expect("ticket json");
    let tid = created.ticket.ticket_id.to_string();

    harness
        .wait_for_status(&tid, TicketStatus::Closed(CloseOutcome::Diagnosed))
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let notifs: TicketNotificationsResponse = harness
        .get_notifications(&tid)
        .await
        .json()
        .await
        .expect("notifs");
    assert!(notifs.policy.muted);
    assert_eq!(notifs.policy.channels, Vec::<String>::new());
    assert_eq!(notifs.deliveries.len(), 0);
    assert_eq!(receiver.captured().len(), 0);

    harness.shutdown().await;
}

// ============================================================================
// 2. 建单显式静音（[] 与 notify_muted=true）在服务端有 default_enabled 时仍零入队，重启后保持静音
// ============================================================================

#[tokio::test]
async fn explicit_mute_on_create_overrides_default_enabled_and_persists_across_restart() {
    let td = tempfile::tempdir().expect("tempdir");
    let db_path = td.path().join("restart.sqlite3");
    let att_dir = td.path().join("attachments");

    let receiver = MockReceiverServer::start(Vec::new()).await;
    let openai = MockOpenAiServer::start(vec![
        ScriptedOpenAiTurn::immediate(openai_request_info_response("c1", "请提供更多信息")),
        ScriptedOpenAiTurn::immediate(openai_finish_response("c2", "diagnosed", "完成")),
    ])
    .await;

    let notifications = NotificationsConfig {
        channels: vec![NotificationChannelConfig::Webhook {
            id: "default-hook".to_owned(),
            display_name: "Default Hook".to_owned(),
            enabled: true,
            default_enabled: true,
            url: receiver.url("/hook"),
            signing_secret: "s".repeat(32),
        }],
        poll_interval_ms: Some(100),
        ..NotificationsConfig::default()
    };

    let harness = M3cHarness::start(
        Some((&db_path, &att_dir)),
        openai.base_url.clone(),
        notifications.clone(),
        OutboundSecurityPolicy::allow_loopback_http_for_tests(),
        vec![1],
    )
    .await;

    // 工单 A：显式传 notify_channels: []
    let tkt_a: TicketEnvelope = harness
        .create_ticket(json!({
            "prompt": "A 显式空数组静音",
            "notify_channels": []
        }))
        .await
        .json()
        .await
        .expect("tkt_a");
    let tid_a = tkt_a.ticket.ticket_id.to_string();
    harness
        .wait_for_status(&tid_a, TicketStatus::Waiting(WaitingReason::NeedInfo))
        .await;

    // 工单 B：显式传 notify_muted: true
    let tkt_b: TicketEnvelope = harness
        .create_ticket(json!({
            "prompt": "B 显式 muted=true",
            "notify_muted": true
        }))
        .await
        .json()
        .await
        .expect("tkt_b");
    let tid_b = tkt_b.ticket.ticket_id.to_string();
    harness
        .wait_for_status(&tid_b, TicketStatus::Closed(CloseOutcome::Diagnosed))
        .await;

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(receiver.captured().len(), 0);
    harness.shutdown().await;

    // 重启服务端复用同一磁盘 SQLite，确认工单 A/B 依然保持静音，且触发急停后依然零入队！
    let restarted = M3cHarness::start(
        Some((&db_path, &att_dir)),
        openai.base_url.clone(),
        notifications,
        OutboundSecurityPolicy::allow_loopback_http_for_tests(),
        vec![1],
    )
    .await;

    for tid in [&tid_a, &tid_b] {
        let notifs: TicketNotificationsResponse = restarted
            .get_notifications(tid)
            .await
            .json()
            .await
            .expect("notifs after restart");
        assert!(notifs.policy.muted, "重启后工单 {tid} 必须保持静音");
        assert!(notifs.policy.updated_at.is_some());
        assert_eq!(notifs.deliveries.len(), 0);
    }

    // 对工单 A 触发急停（原本会产生 Critical 通知），因为持久化静音依然零入队！
    let stop_resp = restarted
        .client
        .post(format!(
            "{}/api/v1/tickets/{tid_a}/emergency-stop",
            restarted.base_url
        ))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "reason": "restart_mute_check" }))
        .send()
        .await
        .expect("stop");
    assert_eq!(stop_resp.status(), StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(200)).await;

    let notifs_after_stop: TicketNotificationsResponse = restarted
        .get_notifications(&tid_a)
        .await
        .json()
        .await
        .expect("notifs after stop");
    assert_eq!(notifs_after_stop.deliveries.len(), 0);
    assert_eq!(receiver.captured().len(), 0);

    restarted.shutdown().await;
}

// ============================================================================
// 3. 动态 PATCH 订阅、422/404 校验、Webhook 签名验签与重试稳定 delivery_id
// ============================================================================

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn dynamic_subscription_patch_validation_signed_webhook_retry_and_emergency_stop() {
    let webhook_a = MockReceiverServer::start(vec![
        MockReceiverAction::Status(500),
        MockReceiverAction::Status(200),
    ])
    .await;
    let webhook_b = MockReceiverServer::start(vec![MockReceiverAction::Status(200)]).await;
    let openai = MockOpenAiServer::start(vec![
        ScriptedOpenAiTurn::immediate(openai_request_info_response("c1", "请提供日志路径")),
        ScriptedOpenAiTurn::immediate(openai_request_info_response("c2", "请确认进程号")),
    ])
    .await;

    let secret_a = "s".repeat(32);
    let secret_b = "k".repeat(32);
    let notifications = NotificationsConfig {
        channels: vec![
            NotificationChannelConfig::Webhook {
                id: "ops-a".to_owned(),
                display_name: "Ops A".to_owned(),
                enabled: true,
                default_enabled: false,
                url: webhook_a.url("/hook-a"),
                signing_secret: secret_a.clone(),
            },
            NotificationChannelConfig::Webhook {
                id: "ops-b".to_owned(),
                display_name: "Ops B".to_owned(),
                enabled: true,
                default_enabled: false,
                url: webhook_b.url("/hook-b"),
                signing_secret: secret_b.clone(),
            },
            NotificationChannelConfig::Webhook {
                id: "ops-disabled".to_owned(),
                display_name: "Disabled Hook".to_owned(),
                enabled: false,
                default_enabled: false,
                url: webhook_b.url("/disabled"),
                signing_secret: "d".repeat(32),
            },
        ],
        poll_interval_ms: Some(150),
        ..NotificationsConfig::default()
    };

    let harness = M3cHarness::start(
        None,
        openai.base_url.clone(),
        notifications,
        OutboundSecurityPolicy::allow_loopback_http_for_tests(),
        vec![1],
    )
    .await;

    // 1. 建单传入未知或禁用通道均返回 422；查询/更新不存在工单返回 404。
    assert_eq!(
        harness
            .create_ticket(json!({ "prompt": "bad", "notify_channels": ["nonexistent"] }))
            .await
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        harness
            .create_ticket(json!({ "prompt": "bad", "notify_channels": ["ops-disabled"] }))
            .await
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        harness.get_notifications("tkt-missing-404").await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        harness
            .patch_notifications("tkt-missing-404", json!({ "muted": true }))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );

    // 2. 先静默建单，进入 NeedInfo（此时零入队）。
    let created: TicketEnvelope = harness
        .create_ticket(json!({ "prompt": "排查服务卡顿" }))
        .await
        .json()
        .await
        .expect("created");
    let tid = created.ticket.ticket_id.to_string();
    harness
        .wait_for_status(&tid, TicketStatus::Waiting(WaitingReason::NeedInfo))
        .await;
    assert_eq!(webhook_a.captured().len(), 0);

    // 3. PATCH 传入禁用通道返回 422；PATCH 订阅 ops-a 返回 200。
    assert_eq!(
        harness
            .patch_notifications(&tid, json!({ "channels": ["ops-disabled"] }))
            .await
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let patched: TicketNotificationPolicyResponse = harness
        .patch_notifications(&tid, json!({ "channels": ["ops-a"] }))
        .await
        .json()
        .await
        .expect("patched");
    assert!(!patched.policy.muted);
    assert_eq!(patched.policy.channels, vec!["ops-a"]);

    // 4. 提交 reply 触发第二轮 NeedInfo -> ops-a 先 500 后重试 200，验签通过且 delivery_id 稳定不变！
    let reply_resp = harness
        .client
        .post(format!("{}/api/v1/tickets/{tid}/reply", harness.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "text": "日志在 /var/log/app.log" }))
        .send()
        .await
        .expect("reply");
    assert_eq!(reply_resp.status(), StatusCode::OK);

    let after_a = harness
        .wait_for_delivery_status(&tid, OutboxStatus::Sent, 1)
        .await;
    assert_eq!(after_a.deliveries[0].channel, "ops-a");
    assert_eq!(after_a.deliveries[0].attempt_count, 2);
    assert_eq!(after_a.deliveries[0].last_error, None);

    let reqs_a = webhook_a.captured();
    assert_eq!(reqs_a.len(), 2);
    assert_eq!(reqs_a[0].path, "/hook-a");
    assert_eq!(
        webhook_b.captured().len(),
        0,
        "未订阅的 ops-b 绝不应收到请求"
    );
    let did_0 = reqs_a[0]
        .headers
        .get(&HEADER_DELIVERY_ID.to_ascii_lowercase())
        .expect("did0");
    let did_1 = reqs_a[1]
        .headers
        .get(&HEADER_DELIVERY_ID.to_ascii_lowercase())
        .expect("did1");
    assert_eq!(did_0, did_1);
    for req in &reqs_a {
        let ts: i64 = req
            .headers
            .get(&HEADER_TIMESTAMP.to_ascii_lowercase())
            .expect("ts")
            .parse()
            .expect("ts i64");
        let sig = req
            .headers
            .get(&HEADER_SIGNATURE.to_ascii_lowercase())
            .expect("sig");
        assert!(verify_webhook_signature(
            &secret_a, ts, did_0, &req.body, sig
        ));
    }

    // 5. 动态 PATCH 切换到 ops-b 并触发急停 -> ops-b 收到合法签名的 Critical 推送。
    let switched: TicketNotificationPolicyResponse = harness
        .patch_notifications(&tid, json!({ "channels": ["ops-b"] }))
        .await
        .json()
        .await
        .expect("switched");
    assert_eq!(switched.policy.channels, vec!["ops-b"]);

    let stop_resp = harness
        .client
        .post(format!(
            "{}/api/v1/tickets/{tid}/emergency-stop",
            harness.base_url
        ))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "reason": "operator_abort" }))
        .send()
        .await
        .expect("stop");
    assert_eq!(stop_resp.status(), StatusCode::OK);

    let after_b = harness
        .wait_for_delivery_status(&tid, OutboxStatus::Sent, 2)
        .await;
    assert_eq!(after_b.deliveries[0].channel, "ops-b");
    let reqs_b = webhook_b.captured();
    assert_eq!(reqs_b.len(), 1);
    assert_eq!(reqs_b[0].path, "/hook-b");
    let did_b = reqs_b[0]
        .headers
        .get(&HEADER_DELIVERY_ID.to_ascii_lowercase())
        .expect("did b");
    let ts_b: i64 = reqs_b[0]
        .headers
        .get(&HEADER_TIMESTAMP.to_ascii_lowercase())
        .expect("ts b")
        .parse()
        .expect("ts i64");
    let sig_b = reqs_b[0]
        .headers
        .get(&HEADER_SIGNATURE.to_ascii_lowercase())
        .expect("sig b");
    assert!(verify_webhook_signature(
        &secret_b,
        ts_b,
        did_b,
        &reqs_b[0].body,
        sig_b
    ));
    let payload_b: Value = serde_json::from_slice(&reqs_b[0].body).expect("json b");
    assert_eq!(payload_b["severity"], "critical");

    harness.shutdown().await;
}

// ============================================================================
// 4. 通知目标挂死/超时/500 绝不反污核心工单状态机
// ============================================================================

#[tokio::test]
async fn failing_or_hanging_webhook_never_blocks_or_pollutes_core_ticket_lifecycle() {
    let hanging_webhook = MockReceiverServer::start(vec![
        MockReceiverAction::DelayedStatus {
            delay: Duration::from_secs(5),
            status: 500,
        },
        MockReceiverAction::Status(500),
    ])
    .await;
    let openai = MockOpenAiServer::start(vec![
        ScriptedOpenAiTurn::immediate(openai_request_info_response("c1", "请提供端口")),
        ScriptedOpenAiTurn::immediate(openai_finish_response("c2", "diagnosed", "问题已定位")),
    ])
    .await;

    let notifications = NotificationsConfig {
        channels: vec![NotificationChannelConfig::Webhook {
            id: "broken-hook".to_owned(),
            display_name: "Broken Hook".to_owned(),
            enabled: true,
            default_enabled: true,
            url: hanging_webhook.url("/broken"),
            signing_secret: "s".repeat(32),
        }],
        poll_interval_ms: Some(150),
        max_attempts: Some(1),
        ..NotificationsConfig::default()
    };

    let policy = OutboundSecurityPolicy::allow_loopback_http_for_tests()
        .with_request_timeout_ms_for_tests(150);
    let harness = M3cHarness::start(
        None,
        openai.base_url.clone(),
        notifications,
        policy,
        vec![1],
    )
    .await;

    let created: TicketEnvelope = harness
        .create_ticket(json!({ "prompt": "测试推送故障隔离" }))
        .await
        .json()
        .await
        .expect("created");
    let tid = created.ticket.ticket_id.to_string();

    // 即使 Webhook 挂死 5 秒，核心工单仍瞬间完成流转进入 NeedInfo。
    harness
        .wait_for_status(&tid, TicketStatus::Waiting(WaitingReason::NeedInfo))
        .await;

    let reply_resp = harness
        .client
        .post(format!("{}/api/v1/tickets/{tid}/reply", harness.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "text": "端口为 8080" }))
        .send()
        .await
        .expect("reply");
    assert_eq!(reply_resp.status(), StatusCode::OK);

    // 核心工单正常结案为 Diagnosed，完全不受外部通知死信影响。
    let detail = harness
        .wait_for_status(&tid, TicketStatus::Closed(CloseOutcome::Diagnosed))
        .await;
    assert_eq!(
        detail.ticket.status,
        TicketStatus::Closed(CloseOutcome::Diagnosed)
    );

    let notifs = harness
        .wait_for_delivery_status(&tid, OutboxStatus::DeadLetter, 2)
        .await;
    assert!(
        notifs
            .deliveries
            .iter()
            .all(|d| d.status == OutboxStatus::DeadLetter)
    );

    harness.shutdown().await;
}

// ============================================================================
// 5. 全链路零泄露审计（HTTP 目录/通知历史、SQLite 磁盘全文件、Debug 输出）
// ============================================================================

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn zero_secret_leakage_across_http_apis_sqlite_files_and_debug_output() {
    let receiver = MockReceiverServer::start(vec![
        MockReceiverAction::Status(401),
        MockReceiverAction::Status(500),
    ])
    .await;
    let openai = MockOpenAiServer::start(vec![ScriptedOpenAiTurn::immediate(
        openai_finish_response("c1", "diagnosed", "零泄露审计完成"),
    )])
    .await;

    let secret_webhook_secret = "s".repeat(32);
    let secret_webhook_path = "aaaa-bbbb-aaaa-bbbb";
    let secret_webhook_url = receiver.url(&format!("/{secret_webhook_path}"));
    let secret_tg_token = "00000000:aaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let secret_tg_chat = "444444444";
    let secret_access_code = "z3k-9w4-n7m";

    let notifications = NotificationsConfig {
        channels: vec![
            NotificationChannelConfig::Webhook {
                id: "audit-hook".to_owned(),
                display_name: "Audit Hook".to_owned(),
                enabled: true,
                default_enabled: true,
                url: secret_webhook_url.clone(),
                signing_secret: secret_webhook_secret.clone(),
            },
            NotificationChannelConfig::Telegram {
                id: "audit-tg".to_owned(),
                display_name: "Audit Telegram".to_owned(),
                enabled: true,
                default_enabled: true,
                api_base_url: Some(receiver.base_url.clone()),
                bot_token: secret_tg_token.to_owned(),
                chat_id: secret_tg_chat.to_owned(),
            },
        ],
        poll_interval_ms: Some(100),
        max_attempts: Some(1),
        ..NotificationsConfig::default()
    };

    // 1. 审计配置 Debug 零泄露。
    let cfg_debug = format!("{notifications:?}");
    for forbidden in [
        secret_webhook_secret.as_str(),
        secret_webhook_path,
        secret_webhook_url.as_str(),
        secret_tg_token,
        secret_tg_chat,
    ] {
        assert!(
            !cfg_debug.contains(forbidden),
            "Debug 输出泄露了 {forbidden}"
        );
    }

    let harness = M3cHarness::start(
        None,
        openai.base_url.clone(),
        notifications,
        OutboundSecurityPolicy::allow_loopback_http_for_tests(),
        vec![1],
    )
    .await;

    // 2. 审计 GET /api/v1/notification-channels 零泄露。
    let catalog_raw = harness
        .client
        .get(format!("{}/api/v1/notification-channels", harness.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .send()
        .await
        .expect("channels")
        .text()
        .await
        .expect("channels text");
    let catalog: NotificationChannelsCatalogResponse =
        serde_json::from_str(&catalog_raw).expect("parse catalog");
    assert_eq!(catalog.channels.len(), 2);

    // 3. 携控制码建单并等待通知写入死信（触发 401/500 错误路径写入 last_error）。
    let created: TicketEnvelope = harness
        .create_ticket(json!({
            "prompt": "零泄露全链路审计",
            "access_code": secret_access_code
        }))
        .await
        .json()
        .await
        .expect("created");
    let tid = created.ticket.ticket_id.to_string();
    harness
        .wait_for_status(&tid, TicketStatus::Closed(CloseOutcome::Diagnosed))
        .await;
    let _ = harness
        .wait_for_delivery_status(&tid, OutboxStatus::DeadLetter, 2)
        .await;

    let notifs_raw = harness
        .get_notifications(&tid)
        .await
        .text()
        .await
        .expect("notifs raw");
    let detail_raw = harness
        .client
        .get(format!("{}/api/v1/tickets/{tid}", harness.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .send()
        .await
        .expect("detail")
        .text()
        .await
        .expect("detail raw");

    let db_path = harness.db_path.clone();
    harness.shutdown().await;

    // 4. 审计全部 HTTP 响应与磁盘 SQLite（主库 + WAL）字节流零泄露！
    let mut disk_blob = Vec::new();
    for suffix in ["", "-wal", "-shm"] {
        let candidate = PathBuf::from(format!("{}{suffix}", db_path.display()));
        if let Ok(bytes) = std::fs::read(&candidate) {
            disk_blob.extend_from_slice(&bytes);
        }
    }
    let disk_text = String::from_utf8_lossy(&disk_blob);

    for (surface, content) in [
        ("GET /api/v1/notification-channels", catalog_raw.as_str()),
        (
            "GET /api/v1/tickets/{id}/notifications",
            notifs_raw.as_str(),
        ),
        ("GET /api/v1/tickets/{id}", detail_raw.as_str()),
        ("SQLite 磁盘文件与 WAL", disk_text.as_ref()),
    ] {
        for forbidden in [
            secret_webhook_secret.as_str(),
            secret_webhook_path,
            secret_webhook_url.as_str(),
            secret_tg_token,
            secret_tg_chat,
            secret_access_code,
        ] {
            assert!(
                !content.contains(forbidden),
                "{surface} 出现敏感信息泄露：{forbidden}"
            );
        }
    }
}
