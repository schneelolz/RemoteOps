//! `RemoteOpsModelProvider` 本地 Axum Mock `OpenAI` HTTP 集成测试。

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{Json, Router, http::StatusCode, routing::post};
use remoteops_ai::{AiClient, AiClientConfig, AiProtocol, ImageDetail, ImageInput};
use remoteops_autopilot_core::{
    AttachmentRef, IdempotencyKey, MessageRole, ModelCallOutcome, ModelCapabilities,
    ModelDataScope, ModelError, ModelMessage, ModelProfileId, ModelProvider, ModelRequest,
    ReasoningEffort, ToolDefinition,
};
use remoteops_autopilot_remoteops::{
    InMemoryAttachmentLoader, ModelPricing, RemoteOpsModelProvider, RemoteOpsModelProviderConfig,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

async fn spawn_mock_openai(router: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("本地端口应可绑定");
    let addr = listener.local_addr().expect("应读取本地监听地址");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    format!("http://{addr}/v1")
}

fn default_pricing() -> ModelPricing {
    ModelPricing {
        input_micros_per_million: 2_000_000,
        cached_input_micros_per_million: 500_000,
        cache_creation_input_micros_per_million: None,
        output_micros_per_million: 8_000_000,
    }
}

fn vision_capabilities() -> ModelCapabilities {
    ModelCapabilities {
        supports_vision: true,
        reasoning_efforts: vec![
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
        ],
        context_window_tokens: 128_000,
        data_scope: ModelDataScope::PrivateCloud,
    }
}

fn build_vision_tool_router(captured: Arc<Mutex<Vec<Value>>>) -> Router {
    Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let store = Arc::clone(&captured);
            async move {
                store.lock().expect("锁不应中毒").push(body);
                Json(json!({
                    "status": "completed",
                    "output": [
                        {
                            "type": "message",
                            "content": [{"type": "output_text", "text": "已识别截图中 502 报错，准备只读检查目标"}]
                        },
                        {
                            "type": "function_call",
                            "call_id": "call-vision-readonly",
                            "name": "remote_action",
                            "arguments": "{\"kind\":\"read_only\",\"tool_name\":\"get_target_info\",\"arguments\":{},\"summary\":\"读取目标主机信息\"}"
                        }
                    ],
                    "usage": {
                        "input_tokens": 2000,
                        "output_tokens": 100,
                        "input_tokens_details": {
                            "cached_tokens": 500
                        }
                    }
                }))
            }
        }),
    )
}

#[tokio::test]
async fn model_adapter_loads_attachment_passes_tool_calls_and_calculates_real_cached_cost() {
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let router = build_vision_tool_router(Arc::clone(&captured));

    let base_url = spawn_mock_openai(router).await;
    let client = Arc::new(
        AiClient::new(AiClientConfig {
            base_url,
            model: "gpt-4.1".to_owned(),
            bearer_token: "secret-model-token".to_owned(),
            protocol: AiProtocol::Responses,
        })
        .expect("AiClient 应构造成功"),
    );

    let loader = Arc::new(InMemoryAttachmentLoader::new());
    let sample_png = ImageInput::from_bytes("image/png", &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A])
        .expect("PNG 应合法")
        .with_detail(ImageDetail::High);
    loader.insert("att-screenshot-502", sample_png.clone());

    let profile_id = ModelProfileId::new("vision-primary").expect("合法 profile id");
    let provider = RemoteOpsModelProvider::new(
        client,
        RemoteOpsModelProviderConfig::new(
            profile_id.clone(),
            vision_capabilities(),
            default_pricing(),
        ),
        loader,
    );

    let request = ModelRequest {
        profile_id,
        messages: vec![ModelMessage {
            role: MessageRole::User,
            text: "请结合截图定位报错原因".to_owned(),
            attachments: vec![AttachmentRef {
                id: "att-screenshot-502".to_owned(),
                media_type: "image/png".to_owned(),
                byte_len: 6,
            }],
            tool_calls: Vec::new(),
            tool_results: Vec::new(),
        }],
        tools: vec![ToolDefinition {
            name: "remote_action".to_owned(),
            description: "执行远端诊断".to_owned(),
            input_schema: json!({"type": "object"}),
        }],
        reasoning_effort: Some(ReasoningEffort::Medium),
        max_output_tokens: Some(512),
        idempotency_key: IdempotencyKey::generate(),
    };

    let outcome = provider.generate(&request).await.expect("模型调用应成功");
    let ModelCallOutcome::Completed(resp) = outcome else {
        panic!("期望 Completed，实际得到 {outcome:?}");
    };

    assert_eq!(
        resp.text.as_deref(),
        Some("已识别截图中 502 报错，准备只读检查目标")
    );
    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].call_id, "call-vision-readonly");
    assert_eq!(resp.tool_calls[0].name, "remote_action");
    assert_eq!(resp.usage.input_tokens, 2_000);
    assert_eq!(resp.usage.cached_input_tokens, 500);
    assert_eq!(resp.usage.output_tokens, 100);
    // (1500 * 2_000_000 + 500 * 500_000 + 100 * 8_000_000) / 1_000_000
    // = (3_000_000_000 + 250_000_000 + 800_000_000) / 1_000_000 = 4_050 micros
    assert_eq!(resp.usage.actual_cost_micros, 4_050);

    let reqs = captured.lock().expect("锁不应中毒");
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0]["input"][0]["content"][1]["image_url"],
        sample_png.to_data_url()
    );
}

#[tokio::test]
async fn model_adapter_estimates_conservatively_when_usage_omitted() {
    let router = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            Json(json!({
                "choices": [{
                    "finish_reason": "stop",
                    "message": {
                        "role": "assistant",
                        "content": "这是缺少 usage 字段的回复，绝不能记为 0 费用。"
                    }
                }]
            }))
        }),
    );

    let base_url = spawn_mock_openai(router).await;
    let client = Arc::new(
        AiClient::new(AiClientConfig {
            base_url,
            model: "no-usage-model".to_owned(),
            bearer_token: "token-no-usage".to_owned(),
            protocol: AiProtocol::ChatCompletions,
        })
        .expect("AiClient 应构造成功"),
    );

    let profile_id = ModelProfileId::new("chat-no-usage").expect("合法 profile id");
    let provider = RemoteOpsModelProvider::without_attachments(
        client,
        RemoteOpsModelProviderConfig::new(
            profile_id.clone(),
            vision_capabilities(),
            default_pricing(),
        ),
    );

    let request = ModelRequest {
        profile_id,
        messages: vec![ModelMessage {
            role: MessageRole::User,
            text: "请分析当前服务延迟问题".to_owned(),
            attachments: Vec::new(),
            tool_calls: Vec::new(),
            tool_results: Vec::new(),
        }],
        tools: Vec::new(),
        reasoning_effort: None,
        max_output_tokens: Some(256),
        idempotency_key: IdempotencyKey::generate(),
    };

    let outcome = provider
        .generate(&request)
        .await
        .expect("缺 usage 调用应成功");
    let ModelCallOutcome::Completed(resp) = outcome else {
        panic!("期望 Completed，实际得到 {outcome:?}");
    };
    assert!(resp.usage.input_tokens > 0);
    assert!(resp.usage.output_tokens > 0);
    assert_eq!(resp.usage.cached_input_tokens, 0);
    assert!(
        resp.usage.actual_cost_micros > 0,
        "缺失 usage 时必须按保守估算计费，绝不能记 0 费用"
    );
}

#[tokio::test]
async fn model_adapter_maps_timeout_to_uncertain_billing_and_http_errors_accurately() {
    let router = Router::new()
        .route(
            "/v1/responses",
            post(|| async {
                tokio::time::sleep(Duration::from_millis(250)).await;
                Json(json!({
                    "status": "completed",
                    "output": [{"type": "message", "content": [{"type": "output_text", "text": "slow"}]}]
                }))
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|| async { (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error": "rate limit"}))) }),
        );

    let base_url = spawn_mock_openai(router).await;

    // 1. 请求发车后超时 -> ModelCallOutcome::UncertainBilling。
    let slow_client = Arc::new(
        AiClient::with_timeout(
            AiClientConfig {
                base_url: base_url.clone(),
                model: "slow-model".to_owned(),
                bearer_token: "token-slow".to_owned(),
                protocol: AiProtocol::Responses,
            },
            Duration::from_millis(60),
        )
        .expect("AiClient 应构造成功"),
    );
    let profile_id = ModelProfileId::new("slow-profile").expect("合法 profile id");
    let slow_provider = RemoteOpsModelProvider::without_attachments(
        slow_client,
        RemoteOpsModelProviderConfig::new(
            profile_id.clone(),
            vision_capabilities(),
            default_pricing(),
        ),
    );
    let request = ModelRequest {
        profile_id,
        messages: vec![ModelMessage {
            role: MessageRole::User,
            text: "触发超时的诊断请求".to_owned(),
            attachments: Vec::new(),
            tool_calls: Vec::new(),
            tool_results: Vec::new(),
        }],
        tools: Vec::new(),
        reasoning_effort: None,
        max_output_tokens: Some(128),
        idempotency_key: IdempotencyKey::generate(),
    };
    let expected_est = slow_provider
        .estimate_cost(&request)
        .expect("预估费用应成功");
    let outcome = slow_provider
        .generate(&request)
        .await
        .expect("超时应返回 UncertainBilling 而非吞掉计费敞口");
    match outcome {
        ModelCallOutcome::UncertainBilling {
            estimated_cost,
            reason,
        } => {
            assert_eq!(estimated_cost, expected_est);
            assert!(estimated_cost.estimated_cost_micros > 0);
            assert_ne!(reason, "");
        }
        other => panic!("期望 UncertainBilling，实际得到 {other:?}"),
    }

    // 2. HTTP 429 -> ModelError::RateLimited。
    let rate_client = Arc::new(
        AiClient::new(AiClientConfig {
            base_url,
            model: "rate-limited".to_owned(),
            bearer_token: "token-rate".to_owned(),
            protocol: AiProtocol::ChatCompletions,
        })
        .expect("AiClient 应构造成功"),
    );
    let rate_profile = ModelProfileId::new("rate-profile").expect("合法 profile id");
    let rate_provider = RemoteOpsModelProvider::without_attachments(
        rate_client,
        RemoteOpsModelProviderConfig::new(
            rate_profile.clone(),
            vision_capabilities(),
            default_pricing(),
        ),
    );
    let mut rate_req = request;
    rate_req.profile_id = rate_profile;
    let err = rate_provider
        .generate(&rate_req)
        .await
        .expect_err("HTTP 429 应返回 RateLimited");
    assert!(matches!(err, ModelError::RateLimited(_)));
}

#[tokio::test]
async fn model_adapter_anthropic_calculates_cache_creation_and_blocks_unsupported_effort() {
    let hit_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits = Arc::clone(&hit_count);

    let router = Router::new().route(
        "/v1/messages",
        post(move || {
            let hits = Arc::clone(&hits);
            async move {
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Json(json!({
                    "id": "msg_adapter_01",
                    "type": "message",
                    "role": "assistant",
                    "stop_reason": "end_turn",
                    "content": [
                        { "type": "thinking", "thinking": "HIDDEN_ADAPTER_THINKING" },
                        { "type": "text", "text": "已完成 Anthropic 只读诊断。" }
                    ],
                    "usage": {
                        "input_tokens": 200,
                        "output_tokens": 100,
                        "cache_read_input_tokens": 1_000,
                        "cache_creation_input_tokens": 500
                    }
                }))
            }
        }),
    );

    let base_url = spawn_mock_openai(router).await;
    let client = Arc::new(
        AiClient::new(AiClientConfig {
            base_url,
            model: "claude-sonnet-mock".to_owned(),
            bearer_token: "dummy-anthropic-adapter-key".to_owned(),
            protocol: AiProtocol::Anthropic,
        })
        .expect("AiClient 构造应成功"),
    );

    let profile_id = ModelProfileId::new("claude-adapter").expect("profile");
    let provider = RemoteOpsModelProvider::without_attachments(
        client,
        RemoteOpsModelProviderConfig::new(
            profile_id.clone(),
            ModelCapabilities {
                supports_vision: true,
                reasoning_efforts: vec![ReasoningEffort::Low, ReasoningEffort::High],
                context_window_tokens: 200_000,
                data_scope: ModelDataScope::PrivateCloud,
            },
            ModelPricing {
                input_micros_per_million: 3_000_000,
                cached_input_micros_per_million: 300_000,
                cache_creation_input_micros_per_million: None,
                output_micros_per_million: 15_000_000,
            },
        ),
    );

    // 1. 不支持的 reasoning_effort（Max）必须在发包前拦截。
    let unsupported_req = ModelRequest {
        profile_id: profile_id.clone(),
        messages: vec![ModelMessage {
            role: MessageRole::User,
            text: "请排查服务日志".to_owned(),
            attachments: Vec::new(),
            tool_calls: Vec::new(),
            tool_results: Vec::new(),
        }],
        tools: Vec::new(),
        reasoning_effort: Some(ReasoningEffort::Max),
        max_output_tokens: Some(1_024),
        idempotency_key: IdempotencyKey::generate(),
    };
    assert!(matches!(
        provider.generate(&unsupported_req).await,
        Err(ModelError::UnsupportedCapability(_))
    ));
    assert_eq!(hit_count.load(std::sync::atomic::Ordering::SeqCst), 0);

    // 2. 支持的 High 档位正常调用，按保守 1.25× 计算 cache_creation 费用（4_275 micros）。
    let supported_req = ModelRequest {
        reasoning_effort: Some(ReasoningEffort::High),
        ..unsupported_req
    };
    let outcome = provider
        .generate(&supported_req)
        .await
        .expect("Anthropic 适配器调用应成功");
    let ModelCallOutcome::Completed(resp) = outcome else {
        panic!("期望 Completed，实际得到 {outcome:?}");
    };
    assert_eq!(resp.text.as_deref(), Some("已完成 Anthropic 只读诊断。"));
    assert_eq!(resp.usage.input_tokens, 1_700);
    assert_eq!(resp.usage.cached_input_tokens, 1_000);
    assert_eq!(resp.usage.output_tokens, 100);
    assert_eq!(resp.usage.actual_cost_micros, 4_275);
}
