//! 基于 `remoteops_ai::AiClient` 的 `ModelProvider` 真实适配器。

use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
    time::Duration,
};

use async_trait::async_trait;
use remoteops_ai::{
    AiClient, AiError, ImageInput, MAX_IMAGES_PER_REQUEST, SingleTurnRequest,
    ToolCall as AiToolCall, ToolDefinition as AiToolDefinition, ToolResult as AiToolResult,
    TurnMessage, TurnRole,
};
use remoteops_autopilot_core::{
    AttachmentRef, CostEstimate, MessageRole, ModelCallOutcome, ModelCapabilities, ModelError,
    ModelMessage, ModelProfileId, ModelProvider, ModelRequest, ModelResponse, ModelUsage,
    ReasoningEffort, ToolCallRequest, ToolDefinition,
};
use serde::{Deserialize, Serialize};

/// 默认预估单轮输出 Token 数（当请求未显式指定 `max_output_tokens` 时使用）。
const DEFAULT_ESTIMATED_OUTPUT_TOKENS: u32 = 1_024;
/// 每张多模态图片在调用前预检时的保守输入 Token 预算。
const CONSERVATIVE_IMAGE_TOKENS: u64 = 1_024;
/// 每条消息的固定结构开销估算 Token 数。
const MESSAGE_OVERHEAD_TOKENS: u64 = 16;

/// 模型按每百万 Token 微单位（1/1,000,000 货币单位）计价配置。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelPricing {
    /// 非缓存输入每百万 Token 费用（微单位）。
    pub input_micros_per_million: u64,
    /// 命中提示缓存的输入每百万 Token 费用（微单位）。
    pub cached_input_micros_per_million: u64,
    /// 写入提示缓存的输入每百万 Token 费用（微单位，例如 Anthropic `cache_creation_input_tokens`；
    /// 未配置时保守按 `1.25×` 非缓存输入单价向上取整核算）。
    #[serde(default)]
    pub cache_creation_input_micros_per_million: Option<u64>,
    /// 输出每百万 Token 费用（微单位）。
    pub output_micros_per_million: u64,
}

impl ModelPricing {
    /// 计算本次调用的微单位费用（向上取整，防止非零用量向下取整为 0 绕过预算硬上限）。
    #[must_use]
    pub fn calculate_cost_micros(
        &self,
        input_tokens: u32,
        cached_input_tokens: u32,
        output_tokens: u32,
    ) -> u64 {
        self.calculate_cost_micros_with_cache_creation(
            input_tokens,
            cached_input_tokens,
            0,
            output_tokens,
        )
    }

    /// 计算包含缓存写入输入（如 Anthropic `cache_creation_input_tokens`）的微单位费用。
    ///
    /// - `input_tokens` 表示总输入 Token 数（含未缓存输入 + `cached_input_tokens` + `cache_creation_input_tokens`）；
    /// - 若未配置 `cache_creation_input_micros_per_million`，按保守 `1.25×` 非缓存输入单价向上取整计算，绝不漏算或低报为 0。
    #[must_use]
    pub fn calculate_cost_micros_with_cache_creation(
        &self,
        input_tokens: u32,
        cached_input_tokens: u32,
        cache_creation_input_tokens: u32,
        output_tokens: u32,
    ) -> u64 {
        let non_cached = u128::from(
            input_tokens
                .saturating_sub(cached_input_tokens)
                .saturating_sub(cache_creation_input_tokens),
        );
        let cached = u128::from(cached_input_tokens.min(input_tokens));
        let cache_creation = u128::from(cache_creation_input_tokens);
        let output = u128::from(output_tokens);

        let cache_creation_rate = match self.cache_creation_input_micros_per_million {
            Some(rate) => u128::from(rate),
            None => u128::from(self.input_micros_per_million)
                .saturating_mul(5)
                .div_ceil(4),
        };

        let weighted = non_cached
            .saturating_mul(u128::from(self.input_micros_per_million))
            .saturating_add(cached.saturating_mul(u128::from(self.cached_input_micros_per_million)))
            .saturating_add(cache_creation.saturating_mul(cache_creation_rate))
            .saturating_add(output.saturating_mul(u128::from(self.output_micros_per_million)));

        if weighted == 0 {
            return 0;
        }
        let micros = weighted.div_ceil(1_000_000);
        u64::try_from(micros).unwrap_or(u64::MAX)
    }
}

/// 按需加载图文附件的轻量接口。
///
/// 仅在向模型发送请求前按 [`AttachmentRef::id`] 临时加载 [`ImageInput`]，
/// 确保图片二进制与 Base64 原文绝不进入 `Checkpoint` 或 `TicketEvent`。
#[async_trait]
pub trait AttachmentLoader: Send + Sync {
    /// 根据附件引用加载经过前置校验的图片输入。
    async fn load_image(&self, attachment: &AttachmentRef) -> Result<ImageInput, ModelError>;
}

/// 默认空附件加载器：无图片附件时无需额外配置，收到附件引用时明确报错。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopAttachmentLoader;

#[async_trait]
impl AttachmentLoader for NoopAttachmentLoader {
    async fn load_image(&self, attachment: &AttachmentRef) -> Result<ImageInput, ModelError> {
        Err(ModelError::UnsupportedCapability(format!(
            "未配置附件加载器，无法按需读取附件 {}",
            attachment.id
        )))
    }
}

/// 内存映射附件加载器（适合轻量宿主与离线集成测试）。
#[derive(Debug, Default)]
pub struct InMemoryAttachmentLoader {
    // 按附件 ID 暂存经校验的图片输入（仅驻留内存，绝不落盘到 Checkpoint/Event）。
    images: RwLock<HashMap<String, ImageInput>>,
}

impl InMemoryAttachmentLoader {
    /// 创建空的内存附件加载器。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记一张图片附件（按 `id` 索引）。
    pub fn insert(&self, id: impl Into<String>, image: ImageInput) {
        self.images
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.into(), image);
    }
}

#[async_trait]
impl AttachmentLoader for InMemoryAttachmentLoader {
    async fn load_image(&self, attachment: &AttachmentRef) -> Result<ImageInput, ModelError> {
        self.images
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&attachment.id)
            .cloned()
            .ok_or_else(|| {
                ModelError::Internal(format!("未找到附件 {} 对应的图片内容", attachment.id))
            })
    }
}

/// `RemoteOpsModelProvider` 构造配置。
#[derive(Clone)]
pub struct RemoteOpsModelProviderConfig {
    /// 对应核心引擎注册的模型档案 ID。
    pub profile_id: ModelProfileId,
    /// 模型能力声明（视觉、推理档位、上下文窗口、数据驻留范围）。
    pub capabilities: ModelCapabilities,
    /// 模型单价配置（微单位/百万 Token）。
    pub pricing: ModelPricing,
    /// 可选覆盖默认预估输出 Token 数（未指定 `max_output_tokens` 时生效）。
    pub default_estimated_output_tokens: u32,
    /// 可选外层单次模型请求超时边界（超时返回 `ModelCallOutcome::UncertainBilling`）。
    pub request_timeout: Option<Duration>,
}

impl RemoteOpsModelProviderConfig {
    /// 构造标准模型适配器配置。
    #[must_use]
    pub const fn new(
        profile_id: ModelProfileId,
        capabilities: ModelCapabilities,
        pricing: ModelPricing,
    ) -> Self {
        Self {
            profile_id,
            capabilities,
            pricing,
            default_estimated_output_tokens: DEFAULT_ESTIMATED_OUTPUT_TOKENS,
            request_timeout: None,
        }
    }

    /// 设置外层单次请求超时上限。
    #[must_use]
    pub const fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = Some(timeout);
        self
    }
}

/// 封装 `remoteops_ai::AiClient` 的真实 `ModelProvider` 适配器。
pub struct RemoteOpsModelProvider {
    // 底层单轮 OpenAI 兼容客户端。
    client: Arc<AiClient>,
    // 模型配置档案唯一标识。
    profile_id: ModelProfileId,
    // 模型四项核心能力声明。
    capabilities: ModelCapabilities,
    // 微单位单价配置。
    pricing: ModelPricing,
    // 按需图片附件加载器。
    attachment_loader: Arc<dyn AttachmentLoader>,
    // 默认预估输出 Token 数。
    default_estimated_output_tokens: u32,
    // 可选外层单次请求超时限制。
    request_timeout: Option<Duration>,
}

impl RemoteOpsModelProvider {
    /// 使用指定 `AiClient`、配置与附件加载器构造模型适配器。
    #[must_use]
    pub fn new(
        client: Arc<AiClient>,
        config: RemoteOpsModelProviderConfig,
        attachment_loader: Arc<dyn AttachmentLoader>,
    ) -> Self {
        Self {
            client,
            profile_id: config.profile_id,
            capabilities: config.capabilities,
            pricing: config.pricing,
            attachment_loader,
            default_estimated_output_tokens: config.default_estimated_output_tokens.max(1),
            request_timeout: config.request_timeout,
        }
    }

    /// 使用默认空附件加载器构造纯文本模型适配器。
    #[must_use]
    pub fn without_attachments(
        client: Arc<AiClient>,
        config: RemoteOpsModelProviderConfig,
    ) -> Self {
        Self::new(client, config, Arc::new(NoopAttachmentLoader))
    }

    fn validate_capabilities(&self, request: &ModelRequest) -> Result<usize, ModelError> {
        let total_attachments = request
            .messages
            .iter()
            .try_fold(0usize, |acc, msg| acc.checked_add(msg.attachments.len()))
            .ok_or_else(|| ModelError::UnsupportedCapability("请求附件数量溢出".to_owned()))?;

        if total_attachments > 0 && !self.capabilities.supports_vision {
            return Err(ModelError::UnsupportedCapability(format!(
                "模型档案 {} 不支持视觉/图片附件输入",
                self.profile_id
            )));
        }
        if total_attachments > MAX_IMAGES_PER_REQUEST {
            return Err(ModelError::UnsupportedCapability(format!(
                "单次请求最多支持 {MAX_IMAGES_PER_REQUEST} 张图片附件，当前包含 {total_attachments} 张"
            )));
        }

        if let Some(effort) = request.reasoning_effort
            && effort != ReasoningEffort::None
            && !self.capabilities.reasoning_efforts.contains(&effort)
        {
            return Err(ModelError::UnsupportedCapability(format!(
                "模型档案 {} 不支持推理档位 {:?}",
                self.profile_id, effort
            )));
        }

        Ok(total_attachments)
    }

    async fn build_turn_messages(
        &self,
        messages: &[ModelMessage],
    ) -> Result<Vec<TurnMessage>, ModelError> {
        let mut turns = Vec::with_capacity(messages.len());
        for message in messages {
            let mut images = Vec::with_capacity(message.attachments.len());
            for attachment in &message.attachments {
                let image = self.attachment_loader.load_image(attachment).await?;
                images.push(image);
            }
            let tool_calls = message
                .tool_calls
                .iter()
                .map(|call| AiToolCall {
                    id: call.call_id.clone(),
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                })
                .collect();
            let tool_results = message
                .tool_results
                .iter()
                .map(|result| AiToolResult {
                    call_id: result.call_id.clone(),
                    name: result.name.clone(),
                    content: serde_json::to_string(&result.output)
                        .unwrap_or_else(|_| "{}".to_owned()),
                    is_error: result.is_error,
                })
                .collect();
            turns.push(TurnMessage {
                role: map_role(message.role),
                text: message.text.clone(),
                images,
                tool_calls,
                tool_results,
            });
        }
        Ok(turns)
    }
}

#[async_trait]
impl ModelProvider for RemoteOpsModelProvider {
    fn profile_id(&self) -> &ModelProfileId {
        &self.profile_id
    }

    fn capabilities(&self) -> ModelCapabilities {
        self.capabilities.clone()
    }

    fn estimate_cost(&self, request: &ModelRequest) -> Result<CostEstimate, ModelError> {
        let total_attachments = self.validate_capabilities(request)?;
        let estimated_input_u64 = estimate_request_input_tokens(request, total_attachments);
        if estimated_input_u64 > u64::from(self.capabilities.context_window_tokens) {
            return Err(ModelError::ContextWindowExceeded(format!(
                "估算输入 {estimated_input_u64} tokens 超出模型上下文窗口上限 {}",
                self.capabilities.context_window_tokens
            )));
        }

        let estimated_input_tokens = u32::try_from(estimated_input_u64).unwrap_or(u32::MAX);
        let estimated_output_tokens = request
            .max_output_tokens
            .unwrap_or(self.default_estimated_output_tokens)
            .max(1);
        let estimated_cost_micros =
            self.pricing
                .calculate_cost_micros(estimated_input_tokens, 0, estimated_output_tokens);

        Ok(CostEstimate {
            estimated_input_tokens,
            estimated_output_tokens,
            estimated_cost_micros,
        })
    }

    async fn generate(&self, request: &ModelRequest) -> Result<ModelCallOutcome, ModelError> {
        let estimate = self.estimate_cost(request)?;
        let turn_messages = self.build_turn_messages(&request.messages).await?;
        let ai_tools = convert_tools(&request.tools);
        let reasoning_effort = map_reasoning_effort(request.reasoning_effort);

        let single_request = SingleTurnRequest {
            messages: &turn_messages,
            tools: &ai_tools,
            reasoning_effort,
            max_output_tokens: request.max_output_tokens,
        };

        let call_result = match self.request_timeout {
            Some(limit) => {
                match tokio::time::timeout(limit, self.client.complete_single_turn(single_request))
                    .await
                {
                    Ok(res) => res,
                    Err(_) => {
                        return Ok(ModelCallOutcome::UncertainBilling {
                            estimated_cost: estimate,
                            reason: format!(
                                "模型单轮请求超过本地等待上限（{} ms），难以确认上游是否已计费",
                                limit.as_millis()
                            ),
                        });
                    }
                }
            }
            None => self.client.complete_single_turn(single_request).await,
        };

        let response = match call_result {
            Ok(resp) => resp,
            Err(AiError::Timeout(reason) | AiError::StreamInterrupted(reason)) => {
                return Ok(ModelCallOutcome::UncertainBilling {
                    estimated_cost: estimate,
                    reason,
                });
            }
            Err(AiError::HttpStatus { status, message }) => {
                return Err(map_http_status_error(status, message));
            }
            Err(AiError::Configuration(message)) => {
                return Err(ModelError::UnsupportedCapability(message));
            }
            Err(AiError::Protocol(message) | AiError::Tool(message)) => {
                return Err(ModelError::Transport(message));
            }
        };

        let usage = match response.usage {
            Some(reported) if reported.reported_by_provider => ModelUsage {
                input_tokens: reported.input_tokens,
                output_tokens: reported.output_tokens,
                cached_input_tokens: reported.cached_input_tokens,
                actual_cost_micros: self.pricing.calculate_cost_micros_with_cache_creation(
                    reported.input_tokens,
                    reported.cached_input_tokens,
                    reported.cache_creation_input_tokens,
                    reported.output_tokens,
                ),
            },
            // 上游省略 usage 时采用保守估算计费，绝不记 0 费用低报绕过预算硬上限。
            _ => {
                let est_output =
                    estimate_response_output_tokens(response.text.as_deref(), &response.tool_calls)
                        .max(1);
                let est_input = estimate.estimated_input_tokens;
                ModelUsage {
                    input_tokens: est_input,
                    output_tokens: est_output,
                    cached_input_tokens: 0,
                    actual_cost_micros: self
                        .pricing
                        .calculate_cost_micros(est_input, 0, est_output),
                }
            }
        };

        let tool_calls = response
            .tool_calls
            .into_iter()
            .map(|call| ToolCallRequest {
                call_id: call.id,
                name: call.name,
                arguments: call.arguments,
            })
            .collect();

        Ok(ModelCallOutcome::Completed(ModelResponse {
            text: response.text,
            tool_calls,
            usage,
            finish_reason: response.finish_reason,
        }))
    }
}

const fn map_role(role: MessageRole) -> TurnRole {
    match role {
        MessageRole::System => TurnRole::System,
        MessageRole::User => TurnRole::User,
        MessageRole::Assistant => TurnRole::Assistant,
        MessageRole::Tool => TurnRole::Tool,
    }
}

const fn map_reasoning_effort(effort: Option<ReasoningEffort>) -> Option<&'static str> {
    match effort {
        None | Some(ReasoningEffort::None) => None,
        Some(ReasoningEffort::Low) => Some("low"),
        Some(ReasoningEffort::Medium) => Some("medium"),
        Some(ReasoningEffort::High) => Some("high"),
        Some(ReasoningEffort::Max) => Some("max"),
    }
}

fn convert_tools(tools: &[ToolDefinition]) -> Vec<AiToolDefinition> {
    tools
        .iter()
        .map(|tool| AiToolDefinition {
            name: tool.name.clone(),
            description: tool.description.clone(),
            parameters: tool.input_schema.clone(),
        })
        .collect()
}

fn map_http_status_error(status: u16, message: String) -> ModelError {
    match status {
        401 | 403 => ModelError::AuthenticationFailed(message),
        429 => ModelError::RateLimited(message),
        500..=599 => ModelError::Unavailable(message),
        _ => ModelError::Transport(message),
    }
}

fn estimate_text_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    // 保守估算：按每 3 个字符/字节取较大值折算 1 token（兼顾中文多字节与英文短词）。
    let char_count = u64::try_from(text.chars().count()).unwrap_or(u64::MAX);
    let byte_count = u64::try_from(text.len()).unwrap_or(u64::MAX);
    char_count.div_ceil(2).max(byte_count.div_ceil(3)).max(1)
}

fn estimate_request_input_tokens(request: &ModelRequest, total_attachments: usize) -> u64 {
    let mut total: u64 = 0;

    for message in &request.messages {
        total = total.saturating_add(MESSAGE_OVERHEAD_TOKENS);
        total = total.saturating_add(estimate_text_tokens(&message.text));
        for call in &message.tool_calls {
            total = total.saturating_add(estimate_text_tokens(&call.name));
            let args_json = serde_json::to_string(&call.arguments).unwrap_or_default();
            total = total.saturating_add(estimate_text_tokens(&args_json));
        }
        for result in &message.tool_results {
            total = total.saturating_add(estimate_text_tokens(&result.name));
            let out_json = serde_json::to_string(&result.output).unwrap_or_default();
            total = total.saturating_add(estimate_text_tokens(&out_json));
        }
    }

    for tool in &request.tools {
        total = total.saturating_add(estimate_text_tokens(&tool.name));
        total = total.saturating_add(estimate_text_tokens(&tool.description));
        let schema_json = serde_json::to_string(&tool.input_schema).unwrap_or_default();
        total = total.saturating_add(estimate_text_tokens(&schema_json));
    }

    let attachment_count = u64::try_from(total_attachments).unwrap_or(u64::MAX);
    total = total.saturating_add(attachment_count.saturating_mul(CONSERVATIVE_IMAGE_TOKENS));
    total.max(1)
}

fn estimate_response_output_tokens(text: Option<&str>, tool_calls: &[AiToolCall]) -> u32 {
    let mut total: u64 = text.map_or(0, estimate_text_tokens);
    for call in tool_calls {
        total = total.saturating_add(estimate_text_tokens(&call.name));
        let args_json = serde_json::to_string(&call.arguments).unwrap_or_default();
        total = total.saturating_add(estimate_text_tokens(&args_json));
    }
    u32::try_from(total.max(1)).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use remoteops_ai::{AiClientConfig, AiProtocol};
    use remoteops_autopilot_core::{IdempotencyKey, ModelDataScope};

    use super::*;

    fn sample_provider(
        supports_vision: bool,
        context_window_tokens: u32,
    ) -> RemoteOpsModelProvider {
        let client = Arc::new(
            AiClient::new(AiClientConfig {
                base_url: "http://127.0.0.1:1/v1".to_owned(),
                model: "test-model".to_owned(),
                bearer_token: "test-token".to_owned(),
                protocol: AiProtocol::Responses,
            })
            .expect("客户端构造应成功"),
        );
        let config = RemoteOpsModelProviderConfig::new(
            ModelProfileId::new("test-profile").expect("合法 profile id"),
            ModelCapabilities {
                supports_vision,
                reasoning_efforts: vec![ReasoningEffort::Low, ReasoningEffort::Medium],
                context_window_tokens,
                data_scope: ModelDataScope::PrivateCloud,
            },
            ModelPricing {
                input_micros_per_million: 2_000_000,
                cached_input_micros_per_million: 500_000,
                cache_creation_input_micros_per_million: None,
                output_micros_per_million: 8_000_000,
            },
        );
        RemoteOpsModelProvider::without_attachments(client, config)
    }

    #[test]
    fn pricing_uses_cached_rate_and_rounds_up_to_prevent_under_reporting() {
        let pricing = ModelPricing {
            input_micros_per_million: 2_000_000,
            cached_input_micros_per_million: 500_000,
            cache_creation_input_micros_per_million: None,
            output_micros_per_million: 8_000_000,
        };
        // 1000 input (400 cached + 600 uncached) + 100 output:
        // (600 * 2_000_000 + 400 * 500_000 + 100 * 8_000_000) / 1_000_000
        // = (1_200_000_000 + 200_000_000 + 800_000_000) / 1_000_000 = 2_200 micros
        assert_eq!(pricing.calculate_cost_micros(1_000, 400, 100), 2_200);

        // 极小非零用量向上取整到 1 micro，绝不记 0 低报。
        let tiny_pricing = ModelPricing {
            input_micros_per_million: 100,
            cached_input_micros_per_million: 10,
            cache_creation_input_micros_per_million: None,
            output_micros_per_million: 100,
        };
        assert_eq!(tiny_pricing.calculate_cost_micros(1, 0, 0), 1);
    }

    #[test]
    fn pricing_supports_explicit_cache_creation_and_conservative_fallback() {
        // 显式单价：input=3_000_000, cache_read=300_000, cache_creation=4_000_000, output=15_000_000
        let explicit = ModelPricing {
            input_micros_per_million: 3_000_000,
            cached_input_micros_per_million: 300_000,
            cache_creation_input_micros_per_million: Some(4_000_000),
            output_micros_per_million: 15_000_000,
        };
        // total=1700 (non_cached=200, cached=1000, cache_creation=500), output=100
        // (200*3M + 1000*0.3M + 500*4M + 100*15M) / 1M = (600 + 300 + 2000 + 1500) = 4400
        assert_eq!(
            explicit.calculate_cost_micros_with_cache_creation(1_700, 1_000, 500, 100),
            4_400
        );

        // 未配置 cache_creation 单价时，保守按 1.25× input_micros_per_million（3_750_000）计算：
        // (200*3M + 1000*0.3M + 500*3.75M + 100*15M) / 1M = 600 + 300 + 1875 + 1500 = 4275
        let fallback = ModelPricing {
            cache_creation_input_micros_per_million: None,
            ..explicit
        };
        assert_eq!(
            fallback.calculate_cost_micros_with_cache_creation(1_700, 1_000, 500, 100),
            4_275
        );
    }

    #[test]
    fn estimate_cost_rejects_unsupported_reasoning_effort() {
        let provider = sample_provider(true, 8_192);
        let unsupported = ModelRequest {
            profile_id: provider.profile_id().clone(),
            messages: vec![ModelMessage {
                role: MessageRole::User,
                text: "测试".to_owned(),
                attachments: Vec::new(),
                tool_calls: Vec::new(),
                tool_results: Vec::new(),
            }],
            tools: Vec::new(),
            reasoning_effort: Some(ReasoningEffort::Max),
            max_output_tokens: Some(64),
            idempotency_key: IdempotencyKey::generate(),
        };
        assert!(matches!(
            provider.estimate_cost(&unsupported),
            Err(ModelError::UnsupportedCapability(_))
        ));

        // 即使 reasoning_efforts 为空，请求非 None 档位也必须拦截。
        let no_reasoning_client = Arc::new(
            AiClient::new(AiClientConfig {
                base_url: "http://127.0.0.1:1/v1".to_owned(),
                model: "plain-model".to_owned(),
                bearer_token: "dummy-model-key".to_owned(),
                protocol: AiProtocol::Responses,
            })
            .expect("client"),
        );
        let no_reasoning_provider = RemoteOpsModelProvider::without_attachments(
            no_reasoning_client,
            RemoteOpsModelProviderConfig::new(
                ModelProfileId::new("plain-profile").expect("id"),
                ModelCapabilities {
                    supports_vision: true,
                    reasoning_efforts: Vec::new(),
                    context_window_tokens: 8_192,
                    data_scope: ModelDataScope::PrivateCloud,
                },
                ModelPricing::default(),
            ),
        );
        let req_low = ModelRequest {
            profile_id: no_reasoning_provider.profile_id().clone(),
            reasoning_effort: Some(ReasoningEffort::Low),
            ..unsupported
        };
        assert!(matches!(
            no_reasoning_provider.estimate_cost(&req_low),
            Err(ModelError::UnsupportedCapability(_))
        ));
    }

    #[test]
    fn estimate_cost_checks_vision_capability_and_context_window() {
        let no_vision = sample_provider(false, 8_192);
        let req_with_image = ModelRequest {
            profile_id: no_vision.profile_id().clone(),
            messages: vec![ModelMessage {
                role: MessageRole::User,
                text: "看图".to_owned(),
                attachments: vec![AttachmentRef {
                    id: "att-1".to_owned(),
                    media_type: "image/png".to_owned(),
                    byte_len: 128,
                }],
                tool_calls: Vec::new(),
                tool_results: Vec::new(),
            }],
            tools: Vec::new(),
            reasoning_effort: None,
            max_output_tokens: Some(128),
            idempotency_key: IdempotencyKey::generate(),
        };
        assert!(matches!(
            no_vision.estimate_cost(&req_with_image),
            Err(ModelError::UnsupportedCapability(_))
        ));

        let tiny_window = sample_provider(true, 64);
        let long_req = ModelRequest {
            profile_id: tiny_window.profile_id().clone(),
            messages: vec![ModelMessage {
                role: MessageRole::User,
                text: "a".repeat(500),
                attachments: Vec::new(),
                tool_calls: Vec::new(),
                tool_results: Vec::new(),
            }],
            tools: Vec::new(),
            reasoning_effort: None,
            max_output_tokens: Some(64),
            idempotency_key: IdempotencyKey::generate(),
        };
        assert!(matches!(
            tiny_window.estimate_cost(&long_req),
            Err(ModelError::ContextWindowExceeded(_))
        ));
    }
}
