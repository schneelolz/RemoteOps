//! `RemoteOps` Autopilot M2-B 8 项离线确定性端到端自动化演练。

mod common;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use common::{
    LoopbackTestRelay, MockAgentEntry, MockOpenAiServer, SAMPLE_PNG_BYTES, ScriptedOpenAiTurn,
    TEST_API_TOKEN, TestServerHarness, collect_sse_frames, openai_finish_response,
    openai_tool_call_response,
};
use remoteops_ai::{ImageInput, MAX_IMAGE_BYTES};
use remoteops_autopilot_core::{
    ActionFingerprint, ActionId, ActionKind, ActionRecord, ActionStatus, AutopilotEngine,
    Checkpoint, CircuitBreakerLimits, CloseOutcome, CommitStepRequest, CommitStepResult,
    CreateTicketRequest, DeviceId, EventSeq, HumanResolutionConfirmation, IdempotencyKey,
    ModelProfileId, PendingActionSnapshot, PermissionLevel, PolicyRuleSet, ReleaseOutcome,
    RemoteChannelKind, RemoteSessionRecord, RemoteSessionStatus, SessionGeneration, SessionId,
    StoreError, SystemClock, TicketCatalog, TicketEvent, TicketId, TicketRecord, TicketStatus,
    TicketStore, WaitingReason,
};
use remoteops_autopilot_server::{EmergencyStopHttpResponse, TicketDetailResponse, TicketEnvelope};
use remoteops_autopilot_sqlite::SqliteTicketStore;
use remoteops_autopilot_worker::{BlockingTicketStoreAdapter, UnavailableRemoteExecutor};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tempfile::tempdir;

// ============================================================================
// 1. 纯看图离线闭环（无 Relay 启动）
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_01_offline_vision_closed_loop_without_relay() {
    let mock_ai = MockOpenAiServer::start(vec![ScriptedOpenAiTurn::immediate(
        openai_finish_response("off-1", "diagnosed", "根据截图定位为本地配置端口冲突"),
    )])
    .await;

    let srv =
        TestServerHarness::start_with_options(None, mock_ai.base_url.clone(), None, None, true)
            .await;

    // 1. /healthz 免鉴权返回健康态与 relay_configured = false。
    let health: Value = srv
        .client
        .get(format!("{}/healthz", srv.base_url))
        .send()
        .await
        .expect("healthz")
        .json()
        .await
        .expect("json");
    assert_eq!(
        health,
        json!({
            "status": "ok",
            "relay_configured": false,
            "controlled_writes_enabled": false
        })
    );

    // 2. 上传 PNG 截图并建单。
    let up = srv.upload_png(SAMPLE_PNG_BYTES).await;
    assert_eq!(up.status(), StatusCode::CREATED);
    let att: Value = up.json().await.expect("att json");
    let att_id = att["id"].as_str().expect("att id").to_owned();

    let created = srv
        .create_ticket_json(json!({
            "prompt": "请分析这张报错截图",
            "attachment_ids": [att_id],
            "selected_context_sources": ["project-pos"]
        }))
        .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let envelope: TicketEnvelope = created.json().await.expect("envelope");
    let tid = envelope.ticket.ticket_id.to_string();

    // 3. SSE 收到完整事件流并在结案后自然结束。
    let frames =
        collect_sse_frames(&srv.client, &srv.base_url, TEST_API_TOKEN, &tid, None, None).await;
    assert!(
        frames.len() >= 4,
        "应包含建单、助手消息、工具结果、状态变更事件"
    );
    assert_eq!(frames.first().expect("first").event_type, "ticket_created");
    assert_eq!(frames.last().expect("last").event_type, "status_changed");

    // 4. 校验 Mock OpenAI 确实收到图片 Base64，且工单详情/列表均显示 Diagnosed 结案。
    let expected_b64 = ImageInput::from_bytes("image/png", SAMPLE_PNG_BYTES)
        .expect("img")
        .base64_data()
        .to_owned();
    {
        let reqs = mock_ai.captured_requests.lock().expect("lock");
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].to_string().contains(&expected_b64));
    }

    let detail: TicketDetailResponse = srv
        .get_ticket_detail(&tid)
        .await
        .json()
        .await
        .expect("detail");
    assert_eq!(
        detail.ticket.status,
        TicketStatus::Closed(CloseOutcome::Diagnosed)
    );
    assert_eq!(detail.remote_session.status, RemoteSessionStatus::None);

    let list_resp: Value = srv
        .client
        .get(format!(
            "{}/api/v1/tickets?status=closed&limit=10",
            srv.base_url
        ))
        .header("Authorization", TestServerHarness::auth_header())
        .send()
        .await
        .expect("list")
        .json()
        .await
        .expect("json");
    assert_eq!(list_resp["items"].as_array().expect("items").len(), 1);
    srv.shutdown().await;
}

// ============================================================================
// 2. 真机只读闭环 + SSE Last-Event-ID 断线续传 + /confirm
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_02_real_device_readonly_sse_last_event_id_resume_and_confirm() {
    let relay = LoopbackTestRelay::start(21).await;
    let raw_code = "k7m-2p9-x4q";
    relay
        .state
        .register_code(raw_code, MockAgentEntry::online("store-pos-m2b-02"));
    let relay_client = relay.connect_client().await;
    let mock_ai = spawn_e2e_02_mock_ai().await;
    let srv = TestServerHarness::start_with_options(
        None,
        mock_ai.base_url.clone(),
        Some(relay_client),
        None,
        true,
    )
    .await;

    let att: Value = srv
        .upload_png(SAMPLE_PNG_BYTES)
        .await
        .json()
        .await
        .expect("att");
    let att_id = att["id"].as_str().expect("id").to_owned();
    let created: TicketEnvelope = srv
        .create_ticket_json(json!({
            "prompt": "收银机异常，附截图与控制码请只读排查",
            "attachment_ids": [att_id],
            "selected_context_sources": ["project-pos"],
            "access_code": raw_code
        }))
        .await
        .json()
        .await
        .expect("create");
    let tid = created.ticket.ticket_id.to_string();

    let part1 = collect_sse_frames(
        &srv.client,
        &srv.base_url,
        TEST_API_TOKEN,
        &tid,
        None,
        Some(2),
    )
    .await;
    assert_eq!(part1.len(), 2);
    let resume_from = part1.last().expect("last").id;
    let part2 = collect_sse_frames(
        &srv.client,
        &srv.base_url,
        TEST_API_TOKEN,
        &tid,
        Some(resume_from),
        None,
    )
    .await;
    assert!(!part2.is_empty());

    let all_ids: Vec<u64> = part1.iter().chain(part2.iter()).map(|f| f.id).collect();
    let expected_ids: Vec<u64> = (1..=u64::try_from(all_ids.len()).expect("u64")).collect();
    assert_eq!(all_ids, expected_ids, "断线续传必须零漏项、零重复");
    assert_eq!(relay.state.pair_count.load(Ordering::SeqCst), 1);
    assert_eq!(relay.state.execute_count.load(Ordering::SeqCst), 1);
    assert_eq!(relay.state.release_count.load(Ordering::SeqCst), 1);

    let closed_seq = *all_ids.last().expect("closed seq");
    verify_confirm_and_sse_reconnect(&srv, &tid, closed_seq).await;
    srv.shutdown().await;
}

async fn spawn_e2e_02_mock_ai() -> MockOpenAiServer {
    MockOpenAiServer::start(vec![
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            Some("先只读查看现场主机名"),
            "call-ro-1",
            "remote_action",
            &json!({
                "kind": "read_only",
                "tool_name": "run_readonly_command",
                "arguments": { "shell": "system", "command": "hostname" },
                "summary": "只读查询主机名"
            })
            .to_string(),
        )),
        ScriptedOpenAiTurn::immediate(openai_finish_response(
            "call-fin-2",
            "diagnosed",
            "已结合截图与现场只读命令完成排查",
        )),
    ])
    .await
}

async fn verify_confirm_and_sse_reconnect(srv: &TestServerHarness, tid: &str, closed_seq: u64) {
    let confirm_resp = srv
        .client
        .post(format!("{}/api/v1/tickets/{tid}/confirm", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({
            "confirmation": "confirmed_resolved",
            "note": "现场已复核解决"
        }))
        .send()
        .await
        .expect("confirm");
    assert_eq!(confirm_resp.status(), StatusCode::OK);

    let after_confirm = collect_sse_frames(
        &srv.client,
        &srv.base_url,
        TEST_API_TOKEN,
        tid,
        Some(closed_seq),
        None,
    )
    .await;
    assert_eq!(after_confirm.len(), 1);
    assert_eq!(after_confirm[0].id, closed_seq + 1);
    assert_eq!(after_confirm[0].event_type, "human_confirmation_recorded");

    let detail: TicketDetailResponse = srv
        .get_ticket_detail(tid)
        .await
        .json()
        .await
        .expect("detail");
    assert_eq!(
        detail.ticket.human_confirmation,
        HumanResolutionConfirmation::ConfirmedResolved
    );
    assert_eq!(detail.remote_session.status, RemoteSessionStatus::None);
}

// ============================================================================
// 3. 无 Relay / 缺码时请求远端动作 -> Waiting(NeedAccessCode) -> 补码续跑结案
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_03_missing_relay_or_access_code_waits_and_submitting_code_resumes() {
    // 3A. 无 Relay 启动时模型请求远端动作 -> 受控转入 Waiting(NeedAccessCode)，绝不 500 或崩盘。
    let remote_call_turn = ScriptedOpenAiTurn::immediate(openai_tool_call_response(
        None,
        "call-need-code",
        "remote_action",
        &json!({
            "kind": "read_only",
            "tool_name": "describe_host_capabilities",
            "arguments": {},
            "summary": "读取宿主只读能力"
        })
        .to_string(),
    ));

    let mock_ai_offline = MockOpenAiServer::start(vec![remote_call_turn.clone()]).await;
    let offline_srv = TestServerHarness::start_with_options(
        None,
        mock_ai_offline.base_url.clone(),
        None,
        None,
        true,
    )
    .await;

    let t_off: TicketEnvelope = offline_srv
        .create_ticket_json(json!({ "prompt": "尝试远端排查（无 Relay）" }))
        .await
        .json()
        .await
        .expect("create");
    let tid_off = t_off.ticket.ticket_id.to_string();
    wait_until_ticket_status(
        &offline_srv,
        &tid_off,
        TicketStatus::Waiting(WaitingReason::NeedAccessCode),
    )
    .await;
    offline_srv.shutdown().await;

    // 3B. 有 Relay 但建单未带控制码 -> 先入 Waiting(NeedAccessCode) -> POST /access-code 补 36 位 UUID 码续跑结案。
    let relay = LoopbackTestRelay::start(8).await;
    let uuid_code = "550e8400-e29b-41d4-a716-446655440000";
    relay
        .state
        .register_code(uuid_code, MockAgentEntry::online("store-pos-03"));
    let relay_client = relay.connect_client().await;

    let mock_ai = MockOpenAiServer::start(vec![
        remote_call_turn,
        ScriptedOpenAiTurn::immediate(openai_finish_response(
            "call-fin-3",
            "diagnosed",
            "补码后成功只读排查并结案",
        )),
    ])
    .await;
    let srv = TestServerHarness::start_with_options(
        None,
        mock_ai.base_url.clone(),
        Some(relay_client),
        None,
        true,
    )
    .await;

    let t_on: TicketEnvelope = srv
        .create_ticket_json(json!({ "prompt": "先不给控制码，等需要再补" }))
        .await
        .json()
        .await
        .expect("create");
    let tid = t_on.ticket.ticket_id.to_string();

    wait_until_ticket_status(
        &srv,
        &tid,
        TicketStatus::Waiting(WaitingReason::NeedAccessCode),
    )
    .await;
    assert_eq!(relay.state.pair_count.load(Ordering::SeqCst), 0);

    let submit_code_resp = srv
        .client
        .post(format!("{}/api/v1/tickets/{tid}/access-code", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "access_code": uuid_code }))
        .send()
        .await
        .expect("submit code");
    assert_eq!(submit_code_resp.status(), StatusCode::OK);
    let submit_body = submit_code_resp.text().await.expect("text");
    assert!(
        !submit_body.contains(uuid_code),
        "/access-code 响应绝不得回显控制码明文"
    );

    wait_until_ticket_status(&srv, &tid, TicketStatus::Closed(CloseOutcome::Diagnosed)).await;
    assert_eq!(relay.state.pair_count.load(Ordering::SeqCst), 1);
    assert_eq!(relay.state.execute_count.load(Ordering::SeqCst), 1);
    srv.shutdown().await;
}

// ============================================================================
// 4. 附件安全边界全覆盖（伪造 MIME、超 10MiB、重复 ID、超 5 张、跨工单越权、孤儿 TTL 清理）
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_04_attachment_security_boundaries_and_orphan_ttl_cleanup() {
    let mock_ai = MockOpenAiServer::start(vec![ScriptedOpenAiTurn::immediate(
        openai_finish_response("f4", "diagnosed", "ok"),
    )])
    .await;
    let srv =
        TestServerHarness::start_with_options(None, mock_ai.base_url.clone(), None, None, true)
            .await;

    // 1. 伪造 MIME（纯文本冒充 image/png）-> 400；不支持 MIME -> 415；超 10MiB -> 413。
    assert_eq!(
        srv.upload_png(b"not a real png image").await.status(),
        StatusCode::BAD_REQUEST
    );
    let unsupported = srv
        .client
        .post(format!("{}/api/v1/attachments", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .header("Content-Type", "text/plain")
        .body(b"hello".to_vec())
        .send()
        .await
        .expect("unsupported");
    assert_eq!(unsupported.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    let mut oversized = vec![0u8; MAX_IMAGE_BYTES + 2048];
    oversized[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    assert_eq!(
        srv.upload_png(&oversized).await.status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );

    // 2. 上传 6 张合法 PNG，验证单条消息重复 ID 与超过 5 张均被拒绝。
    let mut ids = Vec::new();
    for _ in 0..6 {
        let v: Value = srv
            .upload_png(SAMPLE_PNG_BYTES)
            .await
            .json()
            .await
            .expect("v");
        ids.push(v["id"].as_str().expect("id").to_owned());
    }
    assert_eq!(
        srv.create_ticket_json(json!({
            "prompt": "重复附件",
            "attachment_ids": [&ids[0], &ids[0]]
        }))
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        srv.create_ticket_json(json!({
            "prompt": "超过 5 张附件",
            "attachment_ids": &ids
        }))
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );

    // 3. 绑定 ids[0] 给工单 1 后，工单 2 越权引用 ids[0] 必须返回 403。
    let tk1 = srv
        .create_ticket_json(json!({
            "prompt": "工单 1",
            "attachment_ids": [&ids[0]]
        }))
        .await;
    assert_eq!(tk1.status(), StatusCode::CREATED);

    let tk2_hijack = srv
        .create_ticket_json(json!({
            "prompt": "工单 2 越权盗用工单 1 附件",
            "attachment_ids": [&ids[0]]
        }))
        .await;
    assert_eq!(tk2_hijack.status(), StatusCode::FORBIDDEN);

    // 4. 孤儿 TTL 清理：模拟过去 2 小时，仅清理未绑定的 5 个孤儿附件，绝不删除已绑定的 ids[0]。
    let future_now = Utc::now() + ChronoDuration::hours(2);
    let cleaned = srv
        .attachments
        .cleanup_expired_orphans(ChronoDuration::hours(1), future_now)
        .expect("cleanup");
    assert_eq!(cleaned, 5);
    assert!(srv.attachments.get_metadata(&ids[0]).is_some());
    assert!(
        srv.attachments
            .attachment_file_path(&ids[0])
            .expect("path")
            .is_file(),
        "活动工单已绑定附件文件必须完整保留"
    );
    for orphan_id in &ids[1..] {
        assert!(srv.attachments.get_metadata(orphan_id).is_none());
    }
    srv.shutdown().await;
}

// ============================================================================
// 5. 急停抢占慢步骤（慢模型 4 秒期间立刻急停，远短于慢步骤返回 Closed(Aborted) 且不被覆盖）
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_05_emergency_stop_preempts_slow_step_and_blocks_overwrite() {
    let mock_ai = MockOpenAiServer::start(vec![ScriptedOpenAiTurn::delayed(
        Duration::from_secs(4),
        openai_finish_response("slow-fin", "resolved", "迟到响应不应覆盖急停"),
    )])
    .await;
    let srv =
        TestServerHarness::start_with_options(None, mock_ai.base_url.clone(), None, None, true)
            .await;

    let created: TicketEnvelope = srv
        .create_ticket_json(json!({ "prompt": "触发耗时 4 秒的慢模型步骤" }))
        .await
        .json()
        .await
        .expect("create");
    let tid = created.ticket.ticket_id.to_string();

    // 等待慢模型请求确实已发出。
    let wait_start = Instant::now();
    while mock_ai.call_count.load(Ordering::SeqCst) == 0 {
        assert!(
            wait_start.elapsed() < Duration::from_secs(3),
            "模型调用应已发起"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let stop_start = Instant::now();
    let resp = srv
        .client
        .post(format!(
            "{}/api/v1/tickets/{tid}/emergency-stop",
            srv.base_url
        ))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "reason": "运营要求立即中止" }))
        .send()
        .await
        .expect("emergency stop");
    let elapsed = stop_start.elapsed();

    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        elapsed < Duration::from_secs(1),
        "急停接口必须在远短于 4 秒慢步骤时间内返回，实际耗时 {elapsed:?}"
    );

    let stop_body: EmergencyStopHttpResponse = resp.json().await.expect("stop json");
    assert_eq!(
        stop_body.ticket.status,
        TicketStatus::Closed(CloseOutcome::Aborted)
    );

    tokio::time::sleep(Duration::from_millis(150)).await;
    let detail: TicketDetailResponse = srv
        .get_ticket_detail(&tid)
        .await
        .json()
        .await
        .expect("detail");
    assert_eq!(
        detail.ticket.status,
        TicketStatus::Closed(CloseOutcome::Aborted)
    );
    srv.shutdown().await;
}

// ============================================================================
// 6. 并发 VersionConflict 不重复执行
// ============================================================================

struct OneShotConflictStore {
    inner: Arc<BlockingTicketStoreAdapter>,
    inject_once: AtomicBool,
}

#[async_trait]
impl TicketStore for OneShotConflictStore {
    async fn create_ticket(
        &self,
        ticket: TicketRecord,
        initial_checkpoint: Checkpoint,
    ) -> Result<(), StoreError> {
        self.inner.create_ticket(ticket, initial_checkpoint).await
    }
    async fn load_ticket(&self, ticket_id: &TicketId) -> Result<Option<TicketRecord>, StoreError> {
        self.inner.load_ticket(ticket_id).await
    }
    async fn load_checkpoint(
        &self,
        ticket_id: &TicketId,
    ) -> Result<Option<Checkpoint>, StoreError> {
        self.inner.load_checkpoint(ticket_id).await
    }
    async fn list_events(
        &self,
        ticket_id: &TicketId,
        after_seq: Option<EventSeq>,
        limit: usize,
    ) -> Result<Vec<TicketEvent>, StoreError> {
        self.inner.list_events(ticket_id, after_seq, limit).await
    }
    async fn list_actions(&self, ticket_id: &TicketId) -> Result<Vec<ActionRecord>, StoreError> {
        self.inner.list_actions(ticket_id).await
    }
    async fn load_approval(
        &self,
        approval_id: &remoteops_autopilot_core::ApprovalId,
    ) -> Result<Option<remoteops_autopilot_core::ApprovalRecord>, StoreError> {
        self.inner.load_approval(approval_id).await
    }
    async fn load_remote_session(
        &self,
        ticket_id: &TicketId,
    ) -> Result<Option<RemoteSessionRecord>, StoreError> {
        self.inner.load_remote_session(ticket_id).await
    }
    async fn commit_step(
        &self,
        request: CommitStepRequest,
    ) -> Result<CommitStepResult, StoreError> {
        if request.expected_version.value() >= 1 && self.inject_once.swap(false, Ordering::SeqCst) {
            return Err(StoreError::VersionConflict {
                expected: request.expected_version,
                actual: request.expected_version.next().expect("rev"),
            });
        }
        self.inner.commit_step(request).await
    }
    async fn lookup_commit(
        &self,
        ticket_id: &TicketId,
        idempotency_key: &IdempotencyKey,
    ) -> Result<Option<CommitStepResult>, StoreError> {
        self.inner.lookup_commit(ticket_id, idempotency_key).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_06_concurrent_version_conflict_converges_without_replaying_remote_action() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("conflict-e2e.sqlite3");
    let att_dir = dir.path().join("att");
    let sqlite = Arc::new(SqliteTicketStore::open(&db_path).expect("open"));
    let base_adapter = Arc::new(BlockingTicketStoreAdapter::new(sqlite));
    let conflict_store = Arc::new(OneShotConflictStore {
        inner: Arc::clone(&base_adapter),
        inject_once: AtomicBool::new(true),
    });

    let relay = LoopbackTestRelay::start(5).await;
    let code = "741-852-963";
    relay
        .state
        .register_code(code, MockAgentEntry::online("store-pos-06"));
    let relay_client = relay.connect_client().await;

    let mock_ai = MockOpenAiServer::start(vec![
        // 首轮在写 assistant_message 前触发注入的 VersionConflict，尚未执行远端动作。
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            None,
            "call-c1",
            "remote_action",
            &json!({
                "kind": "read_only",
                "tool_name": "describe_host_capabilities",
                "arguments": {},
                "summary": "冲突前规划"
            })
            .to_string(),
        )),
        // 重载后正常推进并仅执行 1 次远端动作。
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            None,
            "call-c2",
            "remote_action",
            &json!({
                "kind": "read_only",
                "tool_name": "describe_host_capabilities",
                "arguments": {},
                "summary": "重载后执行"
            })
            .to_string(),
        )),
        ScriptedOpenAiTurn::immediate(openai_finish_response(
            "call-fin-6",
            "diagnosed",
            "冲突恢复结案",
        )),
    ])
    .await;

    let srv = TestServerHarness::start_with_options(
        Some((&db_path, &att_dir)),
        mock_ai.base_url.clone(),
        Some(relay_client),
        Some((
            conflict_store as Arc<dyn TicketStore>,
            base_adapter as Arc<dyn TicketCatalog>,
        )),
        true,
    )
    .await;

    let created: TicketEnvelope = srv
        .create_ticket_json(json!({
            "prompt": "验证并发乐观锁冲突恢复",
            "access_code": code
        }))
        .await
        .json()
        .await
        .expect("create");
    let tid = created.ticket.ticket_id.to_string();

    wait_until_ticket_status(&srv, &tid, TicketStatus::Closed(CloseOutcome::Diagnosed)).await;
    assert_eq!(
        relay.state.execute_count.load(Ordering::SeqCst),
        1,
        "发生 VersionConflict 后绝不得重复执行远端动作"
    );
    srv.shutdown().await;
}

// ============================================================================
// 7. 模拟进程崩溃与重启恢复（磁盘 SQLite 冷启动验证 Executing->Unknown 且 Active->Uncertain）
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_07_simulated_crash_and_cold_restart_recovery_on_disk_sqlite() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("crash-restart.sqlite3");
    let att_dir = dir.path().join("att");
    let (tid_a, tid_b) = seed_disk_crash_state(&db_path).await;

    // 使用全新 server + worker 冷启动挂载同一磁盘 SQLite（内存绑定已全部丢失）。
    let mock_ai = MockOpenAiServer::start(vec![ScriptedOpenAiTurn::immediate(
        openai_tool_call_response(
            None,
            "ask-after-crash",
            "request_user_info",
            &json!({ "prompt": "重启恢复后请确认现场写操作结果" }).to_string(),
        ),
    )])
    .await;

    let srv = TestServerHarness::start_with_options(
        Some((&db_path, &att_dir)),
        mock_ai.base_url.clone(),
        None,
        None,
        true,
    )
    .await;

    // 验证工单 A：Executing 写动作收敛为 Unknown，旧 Active 会话诚实转为 Uncertain 且保留 target_device_id。
    wait_until_ticket_status(
        &srv,
        tid_a.as_str(),
        TicketStatus::Waiting(WaitingReason::NeedInfo),
    )
    .await;
    let detail_a: TicketDetailResponse = srv
        .get_ticket_detail(tid_a.as_str())
        .await
        .json()
        .await
        .expect("detail a");
    assert_eq!(detail_a.actions.len(), 1);
    assert_eq!(detail_a.actions[0].status, ActionStatus::Unknown);
    assert_eq!(
        detail_a.remote_session.status,
        RemoteSessionStatus::Uncertain
    );
    assert!(matches!(
        detail_a.remote_session.release_outcome,
        Some(ReleaseOutcome::Uncertain { ref reason })
            if reason.contains("worker_restart_lost_in_memory_binding")
    ));
    assert_eq!(
        detail_a
            .checkpoint
            .as_ref()
            .and_then(|cp| cp.target_device_id.as_ref())
            .map(DeviceId::as_str),
        Some("dev-crash-e2e-a")
    );

    // 验证工单 B：保持 Waiting，旧 Active 会话诚实转为 Uncertain（绝不伪报 Confirmed），保留 target_device_id。
    let detail_b: TicketDetailResponse = srv
        .get_ticket_detail(tid_b.as_str())
        .await
        .json()
        .await
        .expect("detail b");
    assert_eq!(
        detail_b.ticket.status,
        TicketStatus::Waiting(WaitingReason::NeedInfo)
    );
    assert_eq!(
        detail_b.remote_session.status,
        RemoteSessionStatus::Uncertain
    );
    assert!(matches!(
        detail_b.remote_session.release_outcome,
        Some(ReleaseOutcome::Uncertain { .. })
    ));
    assert_eq!(
        detail_b
            .checkpoint
            .as_ref()
            .and_then(|cp| cp.target_device_id.as_ref())
            .map(DeviceId::as_str),
        Some("dev-crash-e2e-b")
    );
    srv.shutdown().await;
}

async fn seed_disk_crash_state(db_path: &std::path::Path) -> (TicketId, TicketId) {
    let sqlite = Arc::new(SqliteTicketStore::open(db_path).expect("open"));
    let adapter = Arc::new(BlockingTicketStoreAdapter::new(sqlite));
    let engine = AutopilotEngine::new(
        Arc::clone(&adapter) as Arc<dyn TicketStore>,
        Arc::new(UnavailableRemoteExecutor::new()),
        Arc::new(SystemClock),
        None,
    );
    let profile_id = register_dummy_seed_model(&engine);
    let make_req = |prompt: &str| CreateTicketRequest {
        ticket_id: None,
        initial_prompt: prompt.to_owned(),
        attachments: Vec::new(),
        model_profile_id: profile_id.clone(),
        reasoning_effort: None,
        global_rules: PolicyRuleSet::default(),
        project_rules: Vec::new(),
        selected_context_sources: Vec::new(),
        candidate_context_sources: Vec::new(),
        candidate_identification_mode: false,
        requested_permission: PermissionLevel::ReadOnly,
        circuit_breaker_limits: CircuitBreakerLimits::new(10, 60_000, 1_000_000),
        access_code: None,
    };

    let ta = engine
        .create_ticket(make_req("崩溃工单 A"))
        .await
        .expect("ta");
    let tb = engine
        .create_ticket(make_req("崩溃工单 B"))
        .await
        .expect("tb");
    let now = Utc::now();

    let exec_write = ActionRecord {
        action_id: ActionId::new("act-crash-e2e-write").expect("aid"),
        idempotency_key: IdempotencyKey::generate(),
        kind: ActionKind::WriteBackground,
        status: ActionStatus::Executing,
        tool_name: "restart_service".to_owned(),
        summary: "崩溃遗留写动作".to_owned(),
        fingerprint: ActionFingerprint::compute(
            ActionKind::WriteBackground,
            "restart_service",
            "{}",
        ),
        session_id: Some(SessionId::new("sess-crash-a").expect("sa")),
        session_generation: Some(SessionGeneration::new(11)),
        approval_id: None,
        created_at: now,
        updated_at: now,
        reconciled_by_action_id: None,
    };

    commit_crashed_ticket(
        &adapter,
        &ta.ticket_id,
        "sess-crash-a",
        11,
        "dev-crash-e2e-a",
        None,
        vec![exec_write],
        now,
    )
    .await;
    commit_crashed_ticket(
        &adapter,
        &tb.ticket_id,
        "sess-crash-b",
        4,
        "dev-crash-e2e-b",
        Some(TicketStatus::Waiting(WaitingReason::NeedInfo)),
        Vec::new(),
        now,
    )
    .await;

    (ta.ticket_id, tb.ticket_id)
}

fn register_dummy_seed_model(engine: &AutopilotEngine) -> ModelProfileId {
    let profile_id = ModelProfileId::new("e2e-model").expect("p");
    let ai_client = Arc::new(
        remoteops_ai::AiClient::new(remoteops_ai::AiClientConfig {
            base_url: "http://127.0.0.1:1/v1".to_owned(),
            model: "dummy".to_owned(),
            bearer_token: "dummy".to_owned(),
            protocol: remoteops_ai::AiProtocol::Responses,
        })
        .expect("ai"),
    );
    engine.register_model(Arc::new(
        remoteops_autopilot_remoteops::RemoteOpsModelProvider::without_attachments(
            ai_client,
            remoteops_autopilot_remoteops::RemoteOpsModelProviderConfig::new(
                profile_id.clone(),
                remoteops_autopilot_core::ModelCapabilities {
                    supports_vision: true,
                    reasoning_efforts: Vec::new(),
                    context_window_tokens: 32_768,
                    data_scope: remoteops_autopilot_core::ModelDataScope::PrivateCloud,
                },
                remoteops_autopilot_remoteops::ModelPricing::default(),
            ),
        ),
    ));
    profile_id
}

#[allow(clippy::too_many_arguments)]
async fn commit_crashed_ticket(
    adapter: &BlockingTicketStoreAdapter,
    ticket_id: &TicketId,
    session_id: &str,
    generation: u64,
    device_id: &str,
    updated_status: Option<TicketStatus>,
    actions: Vec<ActionRecord>,
    now: chrono::DateTime<Utc>,
) {
    let ticket = adapter
        .load_ticket(ticket_id)
        .await
        .expect("t")
        .expect("exists");
    let mut cp = adapter
        .load_checkpoint(ticket_id)
        .await
        .expect("cp")
        .expect("exists");
    let sid = SessionId::new(session_id).expect("sid");
    let did = DeviceId::new(device_id).expect("did");
    let gen_id = SessionGeneration::new(generation);
    cp.target_device_id = Some(did.clone());
    cp.session_id = Some(sid.clone());
    cp.session_generation = Some(gen_id);
    for act in &actions {
        cp.pending_actions
            .push(PendingActionSnapshot::from_action_record(act));
    }

    let mut sess = RemoteSessionRecord::disconnected();
    sess.begin_pairing().expect("pair");
    sess.mark_active(sid, gen_id, did, RemoteChannelKind::NativeAi, now)
        .expect("active");

    adapter
        .commit_step(CommitStepRequest {
            ticket_id: ticket_id.clone(),
            expected_version: ticket.revision,
            idempotency_key: IdempotencyKey::generate(),
            updated_status,
            updated_human_confirmation: None,
            updated_remote_session: Some(sess),
            events: Vec::new(),
            actions,
            approvals: Vec::new(),
            checkpoint: cp,
        })
        .await
        .expect("commit crashed ticket");
}

// ============================================================================
// 8. 鉴权、权限封顶与零泄露审计（SQLite 原始字节 + 所有 HTTP 响应 + SSE + Event/Checkpoint）
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_08_auth_permission_cap_context_validation_and_zero_leak_audit() {
    let relay = LoopbackTestRelay::start(9).await;
    let raw_secret_code = "z9q-4w7-m2x";
    relay
        .state
        .register_code(raw_secret_code, MockAgentEntry::online("store-pos-08"));
    let relay_client = relay.connect_client().await;

    let mock_ai = MockOpenAiServer::start(vec![
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            None,
            "call-8",
            "remote_action",
            &json!({
                "kind": "read_only",
                "tool_name": "describe_host_capabilities",
                "arguments": {},
                "summary": "只读能力核验"
            })
            .to_string(),
        )),
        ScriptedOpenAiTurn::immediate(openai_finish_response("fin-8", "diagnosed", "审计结案")),
    ])
    .await;
    let srv = TestServerHarness::start_with_options(
        None,
        mock_ai.base_url.clone(),
        Some(relay_client),
        None,
        true,
    )
    .await;

    assert_auth_permission_and_context_guards(&srv).await;

    let upload_body = srv
        .upload_png(SAMPLE_PNG_BYTES)
        .await
        .text()
        .await
        .expect("up");
    let att_id = serde_json::from_str::<Value>(&upload_body).expect("json")["id"]
        .as_str()
        .expect("id")
        .to_owned();
    let create_body = srv
        .create_ticket_json(json!({
            "prompt": "安全零泄露审计工单",
            "attachment_ids": [att_id],
            "selected_context_sources": ["project-pos"],
            "access_code": raw_secret_code
        }))
        .await
        .text()
        .await
        .expect("create text");
    let tid = serde_json::from_str::<TicketEnvelope>(&create_body)
        .expect("env")
        .ticket
        .ticket_id
        .to_string();

    let sse_frames =
        collect_sse_frames(&srv.client, &srv.base_url, TEST_API_TOKEN, &tid, None, None).await;
    let sse_joined: String = sse_frames.iter().map(|f| f.raw_data.as_str()).collect();
    let detail_body = srv
        .get_ticket_detail(&tid)
        .await
        .text()
        .await
        .expect("detail");
    let list_body = srv
        .client
        .get(format!("{}/api/v1/tickets", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .send()
        .await
        .expect("list")
        .text()
        .await
        .expect("list text");

    assert_zero_secret_leakage(
        &srv.db_path,
        raw_secret_code,
        &[
            ("upload_resp", upload_body.as_str()),
            ("create_resp", create_body.as_str()),
            ("detail_resp", detail_body.as_str()),
            ("list_resp", list_body.as_str()),
            ("sse_stream", sse_joined.as_str()),
        ],
    );
    srv.shutdown().await;
}

async fn assert_auth_permission_and_context_guards(srv: &TestServerHarness) {
    assert_eq!(
        srv.client
            .get(format!("{}/api/v1/tickets", srv.base_url))
            .send()
            .await
            .expect("no token")
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        srv.client
            .get(format!("{}/api/v1/tickets", srv.base_url))
            .header("Authorization", "Bearer cccccccccccccccccccccccc")
            .send()
            .await
            .expect("bad token")
            .status(),
        StatusCode::UNAUTHORIZED
    );
    for forbidden_perm in ["external_approval", "full_access"] {
        let resp = srv
            .create_ticket_json(json!({
                "prompt": "尝试提权",
                "requested_permission": forbidden_perm
            }))
            .await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
    for bad_ctx in ["global-baseline", "project-disabled", "missing-ctx"] {
        let resp = srv
            .create_ticket_json(json!({
                "prompt": "非法背景",
                "selected_context_sources": [bad_ctx]
            }))
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}

fn assert_zero_secret_leakage(
    db_path: &std::path::Path,
    raw_secret_code: &str,
    http_payloads: &[(&str, &str)],
) {
    let img_b64 = ImageInput::from_bytes("image/png", SAMPLE_PNG_BYTES)
        .expect("img")
        .base64_data()
        .to_owned();
    let needles = [
        raw_secret_code,
        "z9q4w7m2x",
        "Z9Q4W7M2X",
        TEST_API_TOKEN,
        img_b64.as_str(),
    ];

    for (label, text) in http_payloads {
        for needle in needles {
            assert!(
                !text.contains(needle),
                "{label} 绝不得泄露敏感内容（命中长度 {}）",
                needle.len()
            );
        }
    }

    let mut raw_db_bytes = std::fs::read(db_path).expect("read sqlite file");
    let wal_path = db_path.with_extension("sqlite3-wal");
    if wal_path.exists() {
        raw_db_bytes.extend(std::fs::read(&wal_path).expect("read wal file"));
    }
    let db_lossy = String::from_utf8_lossy(&raw_db_bytes);
    for needle in needles {
        assert!(
            !db_lossy.contains(needle),
            "磁盘 SQLite/WAL 原始字节绝不得包含敏感内容（命中长度 {}）",
            needle.len()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e2e_reply_with_attachment_wakes_need_info_ticket_to_close() {
    let mock_ai = MockOpenAiServer::start(vec![
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            None,
            "ask-more",
            "request_user_info",
            &json!({ "prompt": "请补充一张报错截图" }).to_string(),
        )),
        ScriptedOpenAiTurn::immediate(openai_finish_response(
            "fin-after-reply",
            "diagnosed",
            "已根据补充截图确认报错根因",
        )),
    ])
    .await;
    let srv =
        TestServerHarness::start_with_options(None, mock_ai.base_url.clone(), None, None, true)
            .await;

    let created: TicketEnvelope = srv
        .create_ticket_json(json!({ "prompt": "系统弹窗报错，先描述一下" }))
        .await
        .json()
        .await
        .expect("create");
    let tid = created.ticket.ticket_id.to_string();
    wait_until_ticket_status(&srv, &tid, TicketStatus::Waiting(WaitingReason::NeedInfo)).await;

    let att: Value = srv
        .upload_png(SAMPLE_PNG_BYTES)
        .await
        .json()
        .await
        .expect("att");
    let att_id = att["id"].as_str().expect("id").to_owned();

    let reply_resp = srv
        .client
        .post(format!("{}/api/v1/tickets/{tid}/reply", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({
            "text": "这是补充的报错截图",
            "attachment_ids": [att_id]
        }))
        .send()
        .await
        .expect("reply");
    assert_eq!(reply_resp.status(), StatusCode::OK);

    wait_until_ticket_status(&srv, &tid, TicketStatus::Closed(CloseOutcome::Diagnosed)).await;
    assert_eq!(mock_ai.call_count.load(Ordering::SeqCst), 2);
    srv.shutdown().await;
}

async fn wait_until_ticket_status(
    srv: &TestServerHarness,
    ticket_id: &str,
    expected: TicketStatus,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let detail: TicketDetailResponse = srv
            .get_ticket_detail(ticket_id)
            .await
            .json()
            .await
            .expect("detail");
        if detail.ticket.status == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "等待工单 {ticket_id} 达到状态 {expected:?} 超时，当前为 {:?}",
            detail.ticket.status
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}
