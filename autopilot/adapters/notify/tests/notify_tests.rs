use std::{
    collections::{HashMap, VecDeque},
    fmt::Write as _,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};
use remoteops_autopilot_core::{
    Checkpoint, Clock, EventSeq, HumanResolutionConfirmation, NotificationEvent,
    NotificationSeverity, Notifier, RemoteSessionRecord, Revision, RunId, TicketId, TicketRecord,
    TicketStatus, TicketStore, WaitingReason,
};
use remoteops_autopilot_notify::{
    DeliveryFailure, DispatcherConfig, DnsResolver, HEADER_DELIVERY_ID, HEADER_SIGNATURE,
    HEADER_TIMESTAMP, NotificationChannelKind, NotificationChannelSender,
    NotificationChannelSummary, NotificationDispatcher, NotificationRegistry,
    OutboundSecurityPolicy, OutboxDelivery, OutboxNotifier, TelegramChannelConfig,
    TelegramChannelSender, WebhookChannelConfig, WebhookChannelSender, compute_hmac_sha256_hex,
    is_blocked_ip, sign_webhook_payload, validate_static_url, verify_webhook_signature,
};
use remoteops_autopilot_sqlite::{
    NewNotificationOutboxEntry, OutboxStatus, SqliteTicketStore, TicketNotificationPolicy,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};

struct ManualClock {
    now: Mutex<DateTime<Utc>>,
}

impl ManualClock {
    fn new(start: DateTime<Utc>) -> Self {
        Self {
            now: Mutex::new(start),
        }
    }

    fn advance(&self, delta: ChronoDuration) {
        let mut guard = self.now.lock().expect("lock clock");
        *guard += delta;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> DateTime<Utc> {
        *self.now.lock().expect("lock clock")
    }
}

fn fixed_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2027, 1, 2, 12, 0, 0)
        .single()
        .expect("valid time")
}

#[derive(Clone, Debug)]
struct CapturedHttpRequest {
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

#[derive(Clone)]
enum MockHttpAction {
    Status {
        code: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    DelayedStatus {
        delay: Duration,
        code: u16,
    },
    StreamLargeBody {
        total_bytes: usize,
    },
}

struct MockHttpServer {
    addr: SocketAddr,
    captured: Arc<Mutex<Vec<CapturedHttpRequest>>>,
    next_path_hits: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl MockHttpServer {
    async fn start(actions: Vec<MockHttpAction>) -> Self {
        let queue = Arc::new(Mutex::new(VecDeque::from(actions)));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let next_hits = Arc::new(AtomicUsize::new(0));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock http");
        let addr = listener.local_addr().expect("local addr");

        let q = Arc::clone(&queue);
        let cap = Arc::clone(&captured);
        let nh = Arc::clone(&next_hits);

        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let q = Arc::clone(&q);
                let cap = Arc::clone(&cap);
                let nh = Arc::clone(&nh);
                tokio::spawn(async move {
                    let Some(req) = read_http_request(&mut stream).await else {
                        return;
                    };
                    if req.path == "/next" {
                        nh.fetch_add(1, Ordering::SeqCst);
                    }
                    cap.lock().expect("lock").push(req);

                    let action =
                        q.lock()
                            .expect("lock")
                            .pop_front()
                            .unwrap_or(MockHttpAction::Status {
                                code: 200,
                                headers: Vec::new(),
                                body: b"ok".to_vec(),
                            });
                    write_mock_response(&mut stream, action).await;
                });
            }
        });

        Self {
            addr,
            captured,
            next_path_hits: next_hits,
            task,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn captured_requests(&self) -> Vec<CapturedHttpRequest> {
        self.captured.lock().expect("lock").clone()
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<CapturedHttpRequest> {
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
        if buf.len() > 256 * 1024 {
            return None;
        }
    };

    let header_text = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = header_text.lines();
    let request_line = lines.next()?;
    let path = request_line.split_whitespace().nth(1)?.to_owned();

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

    Some(CapturedHttpRequest {
        path,
        headers,
        body,
    })
}

async fn write_mock_response(stream: &mut tokio::net::TcpStream, action: MockHttpAction) {
    match action {
        MockHttpAction::Status {
            code,
            headers,
            body,
        } => {
            let mut head = format!(
                "HTTP/1.1 {code} TEST\r\nContent-Length: {}\r\nConnection: close\r\n",
                body.len()
            );
            for (k, v) in headers {
                let _ = write!(head, "{k}: {v}\r\n");
            }
            head.push_str("\r\n");
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(&body).await;
        }
        MockHttpAction::DelayedStatus { delay, code } => {
            tokio::time::sleep(delay).await;
            let resp =
                format!("HTTP/1.1 {code} TEST\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
            let _ = stream.write_all(resp.as_bytes()).await;
        }
        MockHttpAction::StreamLargeBody { total_bytes } => {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {total_bytes}\r\nConnection: close\r\n\r\n"
            );
            if stream.write_all(head.as_bytes()).await.is_err() {
                return;
            }
            let chunk = vec![b'x'; 16 * 1024];
            let mut remaining = total_bytes;
            while remaining > 0 {
                let to_send = remaining.min(chunk.len());
                if stream.write_all(&chunk[..to_send]).await.is_err() {
                    break;
                }
                remaining -= to_send;
            }
        }
    }
}

struct ScriptedDnsResolver {
    responses: Mutex<VecDeque<Result<Vec<SocketAddr>, String>>>,
    calls: AtomicUsize,
}

impl ScriptedDnsResolver {
    fn new(responses: Vec<Result<Vec<SocketAddr>, String>>) -> Self {
        Self {
            responses: Mutex::new(VecDeque::from(responses)),
            calls: AtomicUsize::new(0),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl DnsResolver for ScriptedDnsResolver {
    async fn resolve(&self, _host: &str, _port: u16) -> Result<Vec<SocketAddr>, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.responses
            .lock()
            .expect("lock dns")
            .pop_front()
            .unwrap_or_else(|| Err("no_scripted_dns".to_owned()))
    }
}

async fn seed_ticket(store: &SqliteTicketStore, ticket_id: &str, now: DateTime<Utc>) -> TicketId {
    let tid = TicketId::new(ticket_id).expect("tid");
    let rid = RunId::new("run-notify-1").expect("rid");
    let ticket = TicketRecord {
        ticket_id: tid.clone(),
        active_run_id: rid.clone(),
        status: TicketStatus::Running,
        human_confirmation: HumanResolutionConfirmation::Pending,
        revision: Revision::INITIAL,
        last_event_seq: EventSeq::ZERO,
        remote_session: RemoteSessionRecord::disconnected(),
        created_at: now,
        updated_at: now,
    };
    let cp = Checkpoint::new(tid.clone(), rid, Revision::INITIAL, EventSeq::ZERO, now);
    store
        .create_ticket(ticket, cp)
        .await
        .expect("create ticket");
    tid
}

fn sample_event(ticket_id: &TicketId, now: DateTime<Utc>) -> NotificationEvent {
    NotificationEvent {
        ticket_id: ticket_id.clone(),
        run_id: RunId::new("run-notify-1").expect("rid"),
        severity: NotificationSeverity::ActionRequired,
        title: "需要人工补充信息".to_owned(),
        message: "请确认目标端口状态".to_owned(),
        waiting_reason: Some(WaitingReason::NeedInfo),
        occurred_at: now,
    }
}

// ============================================================================
// 1. RFC 4231 HMAC-SHA256 标准测试向量与 Webhook 常量时间验签
// ============================================================================

#[test]
fn rfc4231_hmac_sha256_standard_vectors_and_webhook_signature_verification() {
    // RFC 4231 Test Case 1
    let key1 = [0x0bu8; 20];
    let expected1 = hex::encode([
        0xb0u8, 0x34, 0x4c, 0x61, 0xd8, 0xdb, 0x38, 0x53, 0x5c, 0xa8, 0xaf, 0xce, 0xaf, 0x0b, 0xf1,
        0x2b, 0x88, 0x1d, 0xc2, 0x00, 0xc9, 0x83, 0x3d, 0xa7, 0x26, 0xe9, 0x37, 0x6c, 0x2e, 0x32,
        0xcf, 0xf7,
    ]);
    assert_eq!(compute_hmac_sha256_hex(&key1, b"Hi There"), expected1);

    // RFC 4231 Test Case 2
    let expected2 = hex::encode([
        0x5bu8, 0xdc, 0xc1, 0x46, 0xbf, 0x60, 0x75, 0x4e, 0x6a, 0x04, 0x24, 0x26, 0x08, 0x95, 0x75,
        0xc7, 0x5a, 0x00, 0x3f, 0x08, 0x9d, 0x27, 0x39, 0x83, 0x9d, 0xec, 0x58, 0xb9, 0x64, 0xec,
        0x38, 0x43,
    ]);
    assert_eq!(
        compute_hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"),
        expected2
    );

    // RFC 4231 Test Case 3
    let key3 = [0xaau8; 20];
    let data3 = [0xddu8; 50];
    let expected3 = hex::encode([
        0x77u8, 0x3e, 0xa9, 0x1e, 0x36, 0x80, 0x0e, 0x46, 0x85, 0x4d, 0xb8, 0xeb, 0xd0, 0x91, 0x81,
        0xa7, 0x29, 0x59, 0x09, 0x8b, 0x3e, 0xf8, 0xc1, 0x22, 0xd9, 0x63, 0x55, 0x14, 0xce, 0xd5,
        0x65, 0xfe,
    ]);
    assert_eq!(compute_hmac_sha256_hex(&key3, &data3), expected3);

    // Webhook 签名与篡改拒签校验（低熵测试密钥）。
    let secret = "s".repeat(32);
    let ts = 1_798_891_200_i64;
    let delivery_id = "dlv-verify-1";
    let body = br#"{"ticket_id":"tkt-1","title":"hello"}"#;

    let sig = sign_webhook_payload(&secret, ts, delivery_id, body);
    assert!(sig.starts_with("sha256="));
    assert!(verify_webhook_signature(
        &secret,
        ts,
        delivery_id,
        body,
        &sig
    ));

    // 任意篡改 body / timestamp / delivery_id / secret / 格式均必须拒签。
    assert!(!verify_webhook_signature(
        &secret,
        ts,
        delivery_id,
        b"{}",
        &sig
    ));
    assert!(!verify_webhook_signature(
        &secret,
        ts + 1,
        delivery_id,
        body,
        &sig
    ));
    assert!(!verify_webhook_signature(
        &secret,
        ts,
        "dlv-other",
        body,
        &sig
    ));
    assert!(!verify_webhook_signature(
        &"x".repeat(32),
        ts,
        delivery_id,
        body,
        &sig
    ));
    assert!(!verify_webhook_signature(
        &secret,
        ts,
        delivery_id,
        body,
        "md5=abcd"
    ));
}

// ============================================================================
// 2. SSRF 静态 URL、IP 黑名单与 DNS Rebinding / resolve_to_addrs 钉死校验
// ============================================================================

#[test]
fn strict_ssrf_policy_blocks_http_credentials_and_all_private_or_mapped_ips() {
    let strict = OutboundSecurityPolicy::strict();

    assert!(validate_static_url("http://example.com/hook", &strict).is_err());
    assert!(validate_static_url("file:///etc/passwd", &strict).is_err());
    assert!(validate_static_url("https://user:pass@example.com/hook", &strict).is_err());
    assert!(validate_static_url("https://localhost/hook", &strict).is_err());
    assert!(validate_static_url("https://sub.localhost/hook", &strict).is_err());
    assert!(validate_static_url("https://127.0.0.1/hook", &strict).is_err());
    assert!(validate_static_url("https://[::1]/hook", &strict).is_err());
    assert!(validate_static_url("https://10.0.0.1/hook", &strict).is_err());
    assert!(validate_static_url("https://169.254.169.254/latest", &strict).is_err());
    assert!(validate_static_url("https://100.64.0.1/hook", &strict).is_err());
    assert!(validate_static_url("https://[fc00::1]/hook", &strict).is_err());
    assert!(validate_static_url("https://[::ffff:127.0.0.1]/hook", &strict).is_err());
    assert!(validate_static_url("https://[::ffff:10.0.0.1]/hook", &strict).is_err());
    assert!(validate_static_url("https://hooks.example.com/notify", &strict).is_ok());

    let blocked_ips = [
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
        IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
        IpAddr::V6(Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 1)),
        IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)),
        IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped()),
        IpAddr::V6(Ipv4Addr::new(10, 0, 0, 1).to_ipv6_mapped()),
        IpAddr::V6(Ipv4Addr::new(192, 168, 1, 1).to_ipv6_mapped()),
    ];
    for ip in blocked_ips {
        assert!(is_blocked_ip(ip, false), "严格模式必须拦截 {ip}");
    }

    assert!(!is_blocked_ip(
        IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
        false
    ));
    assert!(!is_blocked_ip(
        IpAddr::V6(Ipv6Addr::new(0x2606, 0x2800, 0x0220, 0x0001, 0, 0, 0, 1)),
        false
    ));
}

#[tokio::test]
async fn dns_rebinding_is_blocked_and_resolve_to_addrs_pins_validated_ip() {
    let server = MockHttpServer::start(vec![MockHttpAction::Status {
        code: 200,
        headers: Vec::new(),
        body: b"ok".to_vec(),
    }])
    .await;

    // 不可由系统 DNS 解析的 .test 域名：只能通过 resolve_to_addrs 钉死连接成功！
    let resolver = Arc::new(ScriptedDnsResolver::new(vec![
        Ok(vec![server.addr]),
        Ok(vec![
            server.addr,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), server.addr.port()),
        ]),
    ]));
    let clock = Arc::new(ManualClock::new(fixed_time()));
    let sender = WebhookChannelSender::with_resolver(
        WebhookChannelConfig::new(
            format!("http://rebind.example.test:{}/hook", server.addr.port()),
            "s".repeat(32),
        ),
        OutboundSecurityPolicy::allow_loopback_http_for_tests(),
        clock,
        Arc::clone(&resolver) as Arc<dyn DnsResolver>,
    );

    let tid = TicketId::new("tkt-dns").expect("tid");
    let delivery = OutboxDelivery {
        outbox_id: 1,
        delivery_id: "dlv-dns-1".to_owned(),
        channel: "hook".to_owned(),
        attempt_number: 1,
        event: sample_event(&tid, fixed_time()),
    };

    // 第 1 次：DNS 返回合法测试回环 IP，resolve_to_addrs 钉死后直连成功且仅调用 1 次解析器。
    sender
        .send(&delivery)
        .await
        .expect("first pinned delivery ok");
    assert_eq!(resolver.call_count(), 1);
    assert_eq!(server.captured_requests().len(), 1);

    // 第 2 次：DNS 重绑定混入私网 10/8，立刻永久拦截，绝不发起连接。
    let err = sender
        .send(&delivery)
        .await
        .expect_err("rebound private ip must be blocked");
    assert!(matches!(err, DeliveryFailure::Permanent(_)));
    assert_eq!(resolver.call_count(), 2);
    assert_eq!(server.captured_requests().len(), 1);
}

// ============================================================================
// 3. 禁止重定向与 1 MiB 超大响应体有界读取
// ============================================================================

#[tokio::test]
async fn redirect_302_is_permanently_rejected_without_following_and_large_response_is_bounded() {
    let server = MockHttpServer::start(vec![
        MockHttpAction::Status {
            code: 302,
            headers: vec![("Location".to_owned(), "/next".to_owned())],
            body: Vec::new(),
        },
        MockHttpAction::StreamLargeBody {
            total_bytes: 1024 * 1024,
        },
    ])
    .await;

    let now = fixed_time();
    let clock = Arc::new(ManualClock::new(now));
    let sqlite = Arc::new(SqliteTicketStore::open_in_memory().expect("mem"));
    let tid = seed_ticket(&sqlite, "tkt-http-guard", now).await;

    let secret = "s".repeat(32);
    let sender = Arc::new(WebhookChannelSender::new(
        WebhookChannelConfig::new(server.url("/hook"), secret.clone()),
        OutboundSecurityPolicy::allow_loopback_http_for_tests(),
        Arc::clone(&clock) as Arc<dyn Clock>,
    ));

    let mut registry = NotificationRegistry::new();
    registry.register_channel(
        NotificationChannelSummary {
            id: "ops-hook".to_owned(),
            kind: NotificationChannelKind::Webhook,
            display_name: "Ops Hook".to_owned(),
            enabled: true,
            default_enabled: true,
        },
        Some(sender),
        vec![secret, server.url("/hook")],
    );
    let registry = Arc::new(registry);
    let (notifier, wake) = OutboxNotifier::new(
        Arc::clone(&sqlite),
        Arc::clone(&registry),
        Arc::clone(&clock) as Arc<dyn Clock>,
    );
    let dispatcher = NotificationDispatcher::new(
        Arc::clone(&sqlite),
        registry,
        Arc::clone(&clock) as Arc<dyn Clock>,
        wake,
        DispatcherConfig::default(),
    );

    // 第 1 条触发 302 重定向 -> 立即 dead_letter，/next 命中数恒为 0。
    notifier
        .notify(&sample_event(&tid, now))
        .await
        .expect("enqueue 1");
    let report1 = dispatcher.run_once().await.expect("tick 1");
    assert_eq!(report1.dead_lettered, 1);
    assert_eq!(server.next_path_hits.load(Ordering::SeqCst), 0);

    // 第 2 条返回 1 MiB 流式响应 -> 截断读取上限内字节并正常完成。
    notifier
        .notify(&sample_event(&tid, now))
        .await
        .expect("enqueue 2");
    let report2 = dispatcher.run_once().await.expect("tick 2");
    assert_eq!(report2.sent, 1);

    let history = sqlite.list_ticket_notifications(&tid, 10).expect("history");
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].status, OutboxStatus::Sent);
    assert_eq!(history[1].status, OutboxStatus::DeadLetter);
    assert_eq!(history[1].attempt_count, 1);
}

// ============================================================================
// 4. 指数退避重试（保持 delivery_id 不变）、超时重试、4xx 立即死信与耗尽死信
// ============================================================================

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn transient_500_429_timeout_retry_with_stable_delivery_id_and_4xx_dead_letters_immediately()
{
    let server = MockHttpServer::start(vec![
        MockHttpAction::Status {
            code: 500,
            headers: Vec::new(),
            body: b"boom".to_vec(),
        },
        MockHttpAction::Status {
            code: 429,
            headers: Vec::new(),
            body: b"slow down".to_vec(),
        },
        MockHttpAction::DelayedStatus {
            delay: Duration::from_millis(400),
            code: 200,
        },
        MockHttpAction::Status {
            code: 200,
            headers: Vec::new(),
            body: b"ok".to_vec(),
        },
        MockHttpAction::Status {
            code: 400,
            headers: Vec::new(),
            body: b"bad req".to_vec(),
        },
        MockHttpAction::Status {
            code: 404,
            headers: Vec::new(),
            body: b"missing".to_vec(),
        },
    ])
    .await;

    let now = fixed_time();
    let clock = Arc::new(ManualClock::new(now));
    let sqlite = Arc::new(SqliteTicketStore::open_in_memory().expect("mem"));
    let tid = seed_ticket(&sqlite, "tkt-retry", now).await;

    let secret = "s".repeat(32);
    let policy = OutboundSecurityPolicy::allow_loopback_http_for_tests()
        .with_request_timeout_ms_for_tests(120);
    let sender = Arc::new(WebhookChannelSender::new(
        WebhookChannelConfig::new(server.url("/hook"), secret.clone()),
        policy,
        Arc::clone(&clock) as Arc<dyn Clock>,
    ));

    let mut registry = NotificationRegistry::new();
    registry.register_channel(
        NotificationChannelSummary {
            id: "ops-hook".to_owned(),
            kind: NotificationChannelKind::Webhook,
            display_name: "Ops Hook".to_owned(),
            enabled: true,
            default_enabled: true,
        },
        Some(sender),
        vec![secret.clone(), server.url("/hook")],
    );
    let registry = Arc::new(registry);
    let (notifier, wake) = OutboxNotifier::new(
        Arc::clone(&sqlite),
        Arc::clone(&registry),
        Arc::clone(&clock) as Arc<dyn Clock>,
    );
    let dispatcher = NotificationDispatcher::new(
        Arc::clone(&sqlite),
        registry,
        Arc::clone(&clock) as Arc<dyn Clock>,
        wake,
        DispatcherConfig {
            max_attempts: 5,
            retry_backoff_secs: vec![5, 15, 45],
            ..DispatcherConfig::default()
        },
    );

    notifier
        .notify(&sample_event(&tid, now))
        .await
        .expect("enqueue");

    // 尝试 1: 500 -> failed (+5s)
    assert_eq!(dispatcher.run_once().await.expect("t1").retried, 1);
    clock.advance(ChronoDuration::seconds(4));
    assert_eq!(dispatcher.run_once().await.expect("not due").claimed, 0);

    // 尝试 2: 429 -> failed (+15s)
    clock.advance(ChronoDuration::seconds(1));
    assert_eq!(dispatcher.run_once().await.expect("t2").retried, 1);

    // 尝试 3: 超时 -> failed (+45s)
    clock.advance(ChronoDuration::seconds(15));
    assert_eq!(dispatcher.run_once().await.expect("t3").retried, 1);

    // 尝试 4: 200 -> sent
    clock.advance(ChronoDuration::seconds(45));
    assert_eq!(dispatcher.run_once().await.expect("t4").sent, 1);

    // 校验所有重试请求携带完全一致的 X-RemoteOps-Delivery-Id 与合法签名！
    let reqs = server.captured_requests();
    assert_eq!(reqs.len(), 4);
    let first_id = reqs[0]
        .headers
        .get(&HEADER_DELIVERY_ID.to_ascii_lowercase())
        .expect("delivery id header")
        .clone();
    for req in &reqs {
        let did = req
            .headers
            .get(&HEADER_DELIVERY_ID.to_ascii_lowercase())
            .expect("did");
        assert_eq!(did, &first_id, "重试必须携带与首次完全相同的 delivery_id");
        let ts: i64 = req
            .headers
            .get(&HEADER_TIMESTAMP.to_ascii_lowercase())
            .expect("ts")
            .parse()
            .expect("parse ts");
        let sig = req
            .headers
            .get(&HEADER_SIGNATURE.to_ascii_lowercase())
            .expect("sig");
        assert!(verify_webhook_signature(&secret, ts, did, &req.body, sig));
    }

    // 400 与 404 均立即 dead_letter，绝不重试。
    for _ in 0..2 {
        notifier
            .notify(&sample_event(&tid, clock.now()))
            .await
            .expect("enqueue 4xx");
        let rep = dispatcher.run_once().await.expect("tick 4xx");
        assert_eq!(rep.dead_lettered, 1);
    }
    let history = sqlite.list_ticket_notifications(&tid, 10).expect("history");
    assert_eq!(history[0].status, OutboxStatus::DeadLetter);
    assert_eq!(history[0].attempt_count, 1);
    assert_eq!(history[1].status, OutboxStatus::DeadLetter);
    assert_eq!(history[1].attempt_count, 1);
}

#[tokio::test]
async fn retry_exhaustion_transitions_to_dead_letter() {
    let server = MockHttpServer::start(vec![
        MockHttpAction::Status {
            code: 503,
            headers: Vec::new(),
            body: Vec::new(),
        },
        MockHttpAction::Status {
            code: 503,
            headers: Vec::new(),
            body: Vec::new(),
        },
    ])
    .await;

    let now = fixed_time();
    let clock = Arc::new(ManualClock::new(now));
    let sqlite = Arc::new(SqliteTicketStore::open_in_memory().expect("mem"));
    let tid = seed_ticket(&sqlite, "tkt-exhaust", now).await;

    let sender = Arc::new(WebhookChannelSender::new(
        WebhookChannelConfig::new(server.url("/hook"), "s".repeat(32)),
        OutboundSecurityPolicy::allow_loopback_http_for_tests(),
        Arc::clone(&clock) as Arc<dyn Clock>,
    ));
    let mut registry = NotificationRegistry::new();
    registry.register_channel(
        NotificationChannelSummary {
            id: "ops-hook".to_owned(),
            kind: NotificationChannelKind::Webhook,
            display_name: "Ops Hook".to_owned(),
            enabled: true,
            default_enabled: true,
        },
        Some(sender),
        vec!["s".repeat(32)],
    );
    let registry = Arc::new(registry);
    let (notifier, wake) = OutboxNotifier::new(
        Arc::clone(&sqlite),
        Arc::clone(&registry),
        Arc::clone(&clock) as Arc<dyn Clock>,
    );
    let dispatcher = NotificationDispatcher::new(
        Arc::clone(&sqlite),
        registry,
        Arc::clone(&clock) as Arc<dyn Clock>,
        wake,
        DispatcherConfig {
            max_attempts: 2,
            retry_backoff_secs: vec![5],
            ..DispatcherConfig::default()
        },
    );

    notifier
        .notify(&sample_event(&tid, now))
        .await
        .expect("enqueue");
    assert_eq!(dispatcher.run_once().await.expect("attempt 1").retried, 1);
    clock.advance(ChronoDuration::seconds(5));
    assert_eq!(
        dispatcher
            .run_once()
            .await
            .expect("attempt 2")
            .dead_lettered,
        1
    );

    let history = sqlite.list_ticket_notifications(&tid, 10).expect("history");
    assert_eq!(history[0].status, OutboxStatus::DeadLetter);
    assert_eq!(history[0].attempt_count, 2);
}

// ============================================================================
// 5. Telegram 通道与全链路零泄露脱敏（401 / 500 / 断连 / Debug）
// ============================================================================

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn telegram_channel_sends_plain_text_and_never_leaks_token_or_chat_id_on_errors_or_debug() {
    let server = MockHttpServer::start(vec![
        MockHttpAction::Status {
            code: 200,
            headers: Vec::new(),
            body: br#"{"ok":true}"#.to_vec(),
        },
        MockHttpAction::Status {
            code: 401,
            headers: Vec::new(),
            body: b"unauthorized".to_vec(),
        },
        MockHttpAction::Status {
            code: 500,
            headers: Vec::new(),
            body: b"internal".to_vec(),
        },
    ])
    .await;

    let bot_token = "00000000:aaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let chat_id = "111111111";
    let base_url = server.url("");
    let tg_cfg = TelegramChannelConfig::new(Some(base_url.clone()), bot_token, chat_id);
    let wh_cfg = WebhookChannelConfig::new("https://hooks.example.com/aaaa-bbbb", "s".repeat(32));

    // 检查 Debug 输出严格脱敏。
    let debug_dump = format!("{tg_cfg:?} {wh_cfg:?}");
    assert!(!debug_dump.contains(bot_token));
    assert!(!debug_dump.contains(chat_id));
    assert!(!debug_dump.contains(&"s".repeat(32)));
    assert!(!debug_dump.contains("aaaa-bbbb"));

    let now = fixed_time();
    let clock = Arc::new(ManualClock::new(now));
    let sqlite = Arc::new(SqliteTicketStore::open_in_memory().expect("mem"));
    let tid = seed_ticket(&sqlite, "tkt-tg", now).await;

    sqlite
        .set_ticket_notification_policy(&TicketNotificationPolicy {
            ticket_id: tid.clone(),
            muted: false,
            channels: vec!["tg-oncall".to_owned()],
            updated_at: now,
        })
        .expect("set policy");

    let tg_sender = Arc::new(TelegramChannelSender::new(
        tg_cfg,
        OutboundSecurityPolicy::allow_loopback_http_for_tests(),
    ));
    let mut registry = NotificationRegistry::new();
    registry.register_channel(
        NotificationChannelSummary {
            id: "tg-oncall".to_owned(),
            kind: NotificationChannelKind::Telegram,
            display_name: "Telegram Oncall".to_owned(),
            enabled: true,
            default_enabled: false,
        },
        Some(tg_sender),
        vec![bot_token.to_owned(), chat_id.to_owned(), base_url.clone()],
    );
    let registry = Arc::new(registry);
    let (notifier, wake) = OutboxNotifier::new(
        Arc::clone(&sqlite),
        Arc::clone(&registry),
        Arc::clone(&clock) as Arc<dyn Clock>,
    );
    let dispatcher = NotificationDispatcher::new(
        Arc::clone(&sqlite),
        Arc::clone(&registry),
        Arc::clone(&clock) as Arc<dyn Clock>,
        wake,
        DispatcherConfig {
            max_attempts: 2,
            retry_backoff_secs: vec![1],
            ..DispatcherConfig::default()
        },
    );

    // 1. 成功发送 200 OK。
    notifier
        .notify(&sample_event(&tid, now))
        .await
        .expect("enqueue ok");
    assert_eq!(dispatcher.run_once().await.expect("ok").sent, 1);

    let reqs = server.captured_requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].path, format!("/bot{bot_token}/sendMessage"));
    let parsed: serde_json::Value = serde_json::from_slice(&reqs[0].body).expect("json body");
    assert_eq!(parsed["chat_id"], chat_id);
    assert!(
        parsed["text"]
            .as_str()
            .expect("text")
            .contains("需要人工补充信息")
    );

    // 2. 401 -> dead_letter；500 -> failed；检查 last_error 绝不含 bot_token、chat_id 或 /bot。
    notifier
        .notify(&sample_event(&tid, now))
        .await
        .expect("enqueue 401");
    assert_eq!(dispatcher.run_once().await.expect("401").dead_lettered, 1);

    notifier
        .notify(&sample_event(&tid, now))
        .await
        .expect("enqueue 500");
    assert_eq!(dispatcher.run_once().await.expect("500").retried, 1);

    // 3. 模拟断连：关闭 mock server 后再次投递，验证网络错误 last_error 同样绝不泄露 token 或 URL。
    drop(server);
    clock.advance(ChronoDuration::seconds(2));
    assert_eq!(
        dispatcher
            .run_once()
            .await
            .expect("disconnect")
            .dead_lettered,
        1
    );

    let history = sqlite.list_ticket_notifications(&tid, 10).expect("history");
    for entry in &history {
        if let Some(err) = &entry.last_error {
            assert!(
                !err.contains(bot_token),
                "last_error 泄露了 bot_token：{err}"
            );
            assert!(!err.contains(chat_id), "last_error 泄露了 chat_id：{err}");
            assert!(!err.contains("/bot"), "last_error 泄露了 /bot 路径：{err}");
            assert!(!err.contains("http://"), "last_error 泄露了 URL：{err}");
        }
    }

    // 额外验证默认静默：新工单未配置策略且无 default_enabled 通道 -> 0 入队。
    let silent_tid = seed_ticket(&sqlite, "tkt-silent", now).await;
    notifier
        .notify(&sample_event(&silent_tid, now))
        .await
        .expect("silent ok");
    assert_eq!(
        sqlite
            .list_ticket_notifications(&silent_tid, 10)
            .expect("empty")
            .len(),
        0
    );

    // 额外验证直接插入不存在通道时立即进入 dead_letter。
    let orphan = sqlite
        .enqueue_notification(&NewNotificationOutboxEntry {
            delivery_id: None,
            ticket_id: silent_tid,
            run_id: RunId::new("run-notify-1").expect("rid"),
            severity: NotificationSeverity::Info,
            channel: "removed-channel".to_owned(),
            payload_json: serde_json::to_string(&sample_event(&tid, now)).expect("json"),
            next_attempt_at: clock.now(),
            created_at: clock.now(),
        })
        .expect("enqueue orphan");
    assert_eq!(
        dispatcher
            .run_once()
            .await
            .expect("orphan dead")
            .dead_lettered,
        1
    );
    let _ = orphan;
}
