//! 单轮多模态/工具调用请求响应类型、结构化用量解析与协议执行实现。

use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    AiClient, AiError, AiProtocol, ChatFunctionCall, ChatMessage, ChatMessageContent, ChatToolCall,
    ImageInput, ToolCall, ToolDefinition, api_endpoint, chat_tools, image,
    protocol_fallback_status, responses_text, responses_tool_calls, responses_user_item,
};

const ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_ANTHROPIC_MAX_TOKENS: u32 = 4_096;
const ANTHROPIC_THINKING_OUTPUT_HEADROOM: u32 = 1_024;

/// 模型单轮调用返回的结构化 Token 用量。
///
/// 统一口径契约：`input_tokens` 恒表示**总输入 Token 数**（含未缓存输入 + `cached_input_tokens` + `cache_creation_input_tokens`）：
/// - `OpenAI` 协议：`input_tokens` 为原值，`cached_input_tokens` 为 `cached_tokens`，`cache_creation_input_tokens = 0`；
/// - `Anthropic` 协议：`input_tokens = raw_input + cache_read_input_tokens + cache_creation_input_tokens`，
///   `cached_input_tokens = cache_read_input_tokens`，`cache_creation_input_tokens = cache_creation_input_tokens`。
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct TokenUsage {
    /// 本轮总输入 Token 数（含未缓存输入 + `cached_input_tokens` + `cache_creation_input_tokens`）。
    pub input_tokens: u32,
    /// 本轮输出 Token 总数。
    pub output_tokens: u32,
    /// 命中提示缓存的输入 Token 数（`OpenAI` `cached_tokens` / `Anthropic` `cache_read_input_tokens`）。
    pub cached_input_tokens: u32,
    /// 写入提示缓存的输入 Token 数（`Anthropic` `cache_creation_input_tokens`，`OpenAI` 恒为 0）。
    #[serde(default)]
    pub cache_creation_input_tokens: u32,
    /// 是否由上游供应商在响应中明确上报。
    pub reported_by_provider: bool,
}

/// 单轮对话消息角色。
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnRole {
    /// 系统提示消息。
    System,
    /// 用户消息。
    User,
    /// 模型助手消息。
    Assistant,
    /// 工具执行结果消息。
    Tool,
}

/// 回传给模型的单条工具执行结果。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ToolResult {
    /// 对应的工具调用标识。
    pub call_id: String,
    /// 工具名称。
    pub name: String,
    /// 工具执行输出内容。
    pub content: String,
    /// 该工具调用是否以错误结束。
    pub is_error: bool,
}

/// 单轮调用中的结构化对话消息。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TurnMessage {
    /// 消息角色。
    pub role: TurnRole,
    /// 文本内容。
    pub text: String,
    /// 附带的图片列表（调试输出自动隐藏 Base64）。
    pub images: Vec<ImageInput>,
    /// 助手发起的工具调用列表。
    pub tool_calls: Vec<ToolCall>,
    /// 回传的工具调用结果列表。
    pub tool_results: Vec<ToolResult>,
}

impl TurnMessage {
    /// 构造纯文本消息。
    #[must_use]
    pub fn text(role: TurnRole, text: impl Into<String>) -> Self {
        Self {
            role,
            text: text.into(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_results: Vec::new(),
        }
    }
}

/// 单轮生成请求（不触发内部工具循环，原样返回模型文本与工具调用）。
#[derive(Clone, Debug)]
pub struct SingleTurnRequest<'a> {
    /// 单轮请求的完整对话消息列表。
    pub messages: &'a [TurnMessage],
    /// 允许模型调用的工具定义列表。
    pub tools: &'a [ToolDefinition],
    /// 可选推理投入档位字符串（如 `"low"`、`"medium"`、`"high"`）。
    pub reasoning_effort: Option<&'a str>,
    /// 可选最大输出 Token 限制。
    pub max_output_tokens: Option<u32>,
}

/// 单轮生成响应。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SingleTurnResponse {
    /// 模型可见回复文本；若本轮仅发起工具调用则可能为 `None`。
    pub text: Option<String>,
    /// 模型请求执行的工具调用列表。
    pub tool_calls: Vec<ToolCall>,
    /// 上游供应商上报的结构化用量；若上游省略 `usage` 字段则返回 `None`。
    pub usage: Option<TokenUsage>,
    /// 上游返回的结束原因标识。
    pub finish_reason: String,
}

#[derive(Debug)]
struct SingleTurnFailure {
    error: AiError,
    fallback_allowed: bool,
}

impl SingleTurnFailure {
    fn new(error: AiError, fallback_allowed: bool) -> Self {
        Self {
            error,
            fallback_allowed,
        }
    }
}

#[derive(Debug, Deserialize)]
struct SingleTurnResponsesPayload {
    #[serde(default)]
    output: Vec<Value>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    incomplete_details: Option<ResponsesIncompleteDetails>,
    #[serde(default)]
    usage: Option<ResponsesUsage>,
}

#[derive(Debug, Deserialize)]
struct ResponsesIncompleteDetails {
    reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResponsesUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    #[serde(default)]
    input_tokens_details: Option<ResponsesInputTokenDetails>,
}

#[derive(Debug, Deserialize)]
struct ResponsesInputTokenDetails {
    cached_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct SingleTurnChatPayload {
    choices: Vec<SingleTurnChatChoice>,
    #[serde(default)]
    usage: Option<ChatUsage>,
}

#[derive(Debug, Deserialize)]
struct SingleTurnChatChoice {
    message: ChatMessage,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens_details: Option<ChatPromptTokenDetails>,
}

#[derive(Debug, Deserialize)]
struct ChatPromptTokenDetails {
    cached_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct SingleTurnAnthropicPayload {
    #[serde(default)]
    content: Vec<Value>,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    usage: Option<AnthropicUsage>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[allow(clippy::struct_field_names)]
struct AnthropicUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
}

impl AiClient {
    /// 执行单轮模型生成请求，返回结构化文本、工具调用与真实 Token 用量。
    ///
    /// 本方法绝不在内部执行工具循环，将模型返回的 `tool_calls` 原样交回调用方。
    pub async fn complete_single_turn(
        &self,
        request: SingleTurnRequest<'_>,
    ) -> Result<SingleTurnResponse, AiError> {
        validate_single_turn_images(&request)?;
        let result = match self.config.protocol {
            AiProtocol::Responses => self.single_turn_responses(&request).await,
            AiProtocol::ChatCompletions => self.single_turn_chat(&request).await,
            AiProtocol::Anthropic => self.single_turn_anthropic(&request).await,
            AiProtocol::Auto => match self.single_turn_responses(&request).await {
                Ok(response) => Ok(response),
                Err(failure) if failure.fallback_allowed => self.single_turn_chat(&request).await,
                Err(failure) => Err(failure),
            },
        };
        result.map_err(|failure| self.redact_ai_error(failure.error))
    }

    async fn single_turn_responses(
        &self,
        request: &SingleTurnRequest<'_>,
    ) -> Result<SingleTurnResponse, SingleTurnFailure> {
        let body = build_responses_body(&self.config.model, request)?;
        let bytes = self.post_json_single_turn("responses", &body, true).await?;
        let payload = serde_json::from_slice::<SingleTurnResponsesPayload>(&bytes)
            .map_err(|error| parse_json_failure("Responses API", &error))?;

        let tool_calls = responses_tool_calls(&payload.output)
            .map_err(|error| SingleTurnFailure::new(AiError::Protocol(error.message), false))?;
        let raw_text = responses_text(&payload.output);
        let text = (!raw_text.trim().is_empty()).then_some(raw_text);
        if text.is_none() && tool_calls.is_empty() {
            return Err(SingleTurnFailure::new(
                AiError::Protocol("Responses API 没有返回文字回答或工具调用".to_owned()),
                true,
            ));
        }

        let finish_reason = if !tool_calls.is_empty() {
            "tool_calls".to_owned()
        } else if let Some(reason) = payload
            .incomplete_details
            .and_then(|details| details.reason)
            .filter(|reason| !reason.trim().is_empty())
        {
            reason
        } else {
            payload
                .status
                .filter(|status| !status.trim().is_empty())
                .unwrap_or_else(|| "completed".to_owned())
        };

        Ok(SingleTurnResponse {
            text,
            tool_calls,
            usage: payload.usage.and_then(parse_responses_usage),
            finish_reason,
        })
    }

    async fn single_turn_chat(
        &self,
        request: &SingleTurnRequest<'_>,
    ) -> Result<SingleTurnResponse, SingleTurnFailure> {
        let body = build_chat_body(&self.config.model, request)?;
        let bytes = self
            .post_json_single_turn("chat/completions", &body, false)
            .await?;
        let payload = serde_json::from_slice::<SingleTurnChatPayload>(&bytes)
            .map_err(|error| parse_json_failure("Chat Completions", &error))?;

        let choice = payload.choices.into_iter().next().ok_or_else(|| {
            SingleTurnFailure::new(AiError::Protocol("接口没有返回候选回答".to_owned()), false)
        })?;

        let mut tool_calls = Vec::new();
        for call in choice.message.tool_calls.unwrap_or_default() {
            let arguments = serde_json::from_str(&call.function.arguments).map_err(|error| {
                SingleTurnFailure::new(AiError::Protocol(format!("工具参数无效：{error}")), false)
            })?;
            tool_calls.push(ToolCall {
                id: call.id,
                name: call.function.name,
                arguments,
            });
        }

        let text = choice
            .message
            .content
            .and_then(ChatMessageContent::into_non_empty_text);
        if text.is_none() && tool_calls.is_empty() {
            return Err(SingleTurnFailure::new(
                AiError::Protocol("Chat Completions 没有返回文字回答或工具调用".to_owned()),
                false,
            ));
        }

        let finish_reason = choice
            .finish_reason
            .filter(|reason| !reason.trim().is_empty())
            .unwrap_or_else(|| {
                if tool_calls.is_empty() {
                    "stop".to_owned()
                } else {
                    "tool_calls".to_owned()
                }
            });

        Ok(SingleTurnResponse {
            text,
            tool_calls,
            usage: payload.usage.and_then(parse_chat_usage),
            finish_reason,
        })
    }

    async fn single_turn_anthropic(
        &self,
        request: &SingleTurnRequest<'_>,
    ) -> Result<SingleTurnResponse, SingleTurnFailure> {
        let body = build_anthropic_body(&self.config.model, request)?;
        let bytes = self.post_json_anthropic(&body).await?;
        let payload = serde_json::from_slice::<SingleTurnAnthropicPayload>(&bytes)
            .map_err(|error| parse_json_failure("Anthropic Messages", &error))?;

        let (text, tool_calls) = parse_anthropic_content(&payload.content)?;
        if text.is_none() && tool_calls.is_empty() {
            return Err(SingleTurnFailure::new(
                AiError::Protocol("Anthropic Messages 没有返回文字回答或工具调用".to_owned()),
                false,
            ));
        }

        let finish_reason = if tool_calls.is_empty() {
            payload
                .stop_reason
                .filter(|reason| !reason.trim().is_empty())
                .unwrap_or_else(|| "end_turn".to_owned())
        } else {
            "tool_calls".to_owned()
        };

        Ok(SingleTurnResponse {
            text,
            tool_calls,
            usage: payload.usage.and_then(parse_anthropic_usage),
            finish_reason,
        })
    }

    async fn post_json_anthropic(&self, body: &Value) -> Result<Vec<u8>, SingleTurnFailure> {
        let response = self
            .http
            .post(api_endpoint(&self.config.base_url, "messages"))
            .header("x-api-key", &self.config.bearer_token)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(body)
            .send()
            .await
            .map_err(|error| classify_send_error(&error))?;

        let status = response.status();
        if !status.is_success() {
            return Err(classify_http_status("messages", status, false));
        }

        response
            .bytes()
            .await
            .map(|bytes| bytes.to_vec())
            .map_err(|error| classify_body_error(&error))
    }

    async fn post_json_single_turn(
        &self,
        operation: &str,
        body: &Value,
        allow_status_fallback: bool,
    ) -> Result<Vec<u8>, SingleTurnFailure> {
        let response = self
            .http
            .post(api_endpoint(&self.config.base_url, operation))
            .bearer_auth(&self.config.bearer_token)
            .json(body)
            .send()
            .await
            .map_err(|error| classify_send_error(&error))?;

        let status = response.status();
        if !status.is_success() {
            return Err(classify_http_status(
                operation,
                status,
                allow_status_fallback,
            ));
        }

        response
            .bytes()
            .await
            .map(|bytes| bytes.to_vec())
            .map_err(|error| classify_body_error(&error))
    }

    fn redact_ai_error(&self, error: AiError) -> AiError {
        match error {
            AiError::Configuration(msg) => AiError::Configuration(self.redact_error(&msg)),
            AiError::Protocol(msg) => AiError::Protocol(self.redact_error(&msg)),
            AiError::Tool(msg) => AiError::Tool(self.redact_error(&msg)),
            AiError::Timeout(msg) => AiError::Timeout(self.redact_error(&msg)),
            AiError::StreamInterrupted(msg) => AiError::StreamInterrupted(self.redact_error(&msg)),
            AiError::HttpStatus { status, message } => AiError::HttpStatus {
                status,
                message: self.redact_error(&message),
            },
        }
    }
}

fn validate_single_turn_images(request: &SingleTurnRequest<'_>) -> Result<(), AiError> {
    let total_images = request
        .messages
        .iter()
        .try_fold(0usize, |acc, msg| acc.checked_add(msg.images.len()))
        .ok_or_else(|| AiError::Configuration("单次请求图片数量超出范围".to_owned()))?;
    image::validate_image_count(total_images)
}

fn build_responses_body(
    model: &str,
    request: &SingleTurnRequest<'_>,
) -> Result<Value, SingleTurnFailure> {
    let mut system_parts = Vec::new();
    let mut input = Vec::new();

    for message in request.messages {
        match message.role {
            TurnRole::System => {
                if !message.text.trim().is_empty() {
                    system_parts.push(message.text.as_str());
                }
            }
            TurnRole::User => {
                input.push(responses_user_item(&message.text, &message.images));
            }
            TurnRole::Assistant => {
                if !message.text.is_empty() {
                    input.push(serde_json::json!({
                        "role": "assistant",
                        "content": message.text
                    }));
                }
                for call in &message.tool_calls {
                    let arguments =
                        serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".to_owned());
                    input.push(serde_json::json!({
                        "type": "function_call",
                        "call_id": call.id,
                        "name": call.name,
                        "arguments": arguments
                    }));
                }
            }
            TurnRole::Tool => {
                for result in &message.tool_results {
                    input.push(serde_json::json!({
                        "type": "function_call_output",
                        "call_id": result.call_id,
                        "output": result.content
                    }));
                }
                if !message.images.is_empty() {
                    input.push(responses_user_item(&message.text, &message.images));
                }
            }
        }
    }

    let mut body = serde_json::Map::new();
    body.insert("model".to_owned(), Value::String(model.to_owned()));
    if !system_parts.is_empty() {
        body.insert(
            "instructions".to_owned(),
            Value::String(system_parts.join("\n\n")),
        );
    }
    body.insert("input".to_owned(), Value::Array(input));
    if !request.tools.is_empty() {
        body.insert(
            "tools".to_owned(),
            Value::Array(responses_single_turn_tools(request.tools)),
        );
        body.insert("tool_choice".to_owned(), Value::String("auto".to_owned()));
    }
    if let Some(effort) = normalize_openai_responses_effort(request.reasoning_effort)? {
        body.insert(
            "reasoning".to_owned(),
            serde_json::json!({ "effort": effort }),
        );
    }
    if let Some(max_output_tokens) = request.max_output_tokens {
        body.insert(
            "max_output_tokens".to_owned(),
            Value::from(max_output_tokens),
        );
    }
    Ok(Value::Object(body))
}

fn responses_single_turn_tools(tools: &[ToolDefinition]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            serde_json::json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters
            })
        })
        .collect()
}

fn build_chat_body(
    model: &str,
    request: &SingleTurnRequest<'_>,
) -> Result<Value, SingleTurnFailure> {
    let mut messages = Vec::new();
    for message in request.messages {
        match message.role {
            TurnRole::System => {
                messages.push(ChatMessage::plain("system", &message.text));
            }
            TurnRole::User => {
                messages.push(ChatMessage::user_with_images(
                    &message.text,
                    &message.images,
                ));
            }
            TurnRole::Assistant => {
                let tool_calls = (!message.tool_calls.is_empty()).then(|| {
                    message
                        .tool_calls
                        .iter()
                        .map(|call| ChatToolCall {
                            id: call.id.clone(),
                            function: ChatFunctionCall {
                                name: call.name.clone(),
                                arguments: serde_json::to_string(&call.arguments)
                                    .unwrap_or_else(|_| "{}".to_owned()),
                            },
                            call_type: "function".to_owned(),
                        })
                        .collect()
                });
                let content = (!message.text.is_empty())
                    .then(|| ChatMessageContent::Text(message.text.clone()));
                messages.push(ChatMessage {
                    role: "assistant".to_owned(),
                    content,
                    tool_calls,
                    tool_call_id: None,
                });
            }
            TurnRole::Tool => {
                for result in &message.tool_results {
                    messages.push(ChatMessage {
                        role: "tool".to_owned(),
                        content: Some(ChatMessageContent::Text(result.content.clone())),
                        tool_calls: None,
                        tool_call_id: Some(result.call_id.clone()),
                    });
                }
                if !message.images.is_empty() {
                    messages.push(ChatMessage::user_with_images(
                        &message.text,
                        &message.images,
                    ));
                }
            }
        }
    }

    let mut body = serde_json::Map::new();
    body.insert("model".to_owned(), Value::String(model.to_owned()));
    body.insert(
        "messages".to_owned(),
        serde_json::to_value(messages).unwrap_or_else(|_| Value::Array(Vec::new())),
    );
    if !request.tools.is_empty() {
        body.insert("tools".to_owned(), Value::Array(chat_tools(request.tools)));
        body.insert("tool_choice".to_owned(), Value::String("auto".to_owned()));
    }
    if let Some(effort) = normalize_openai_chat_effort(request.reasoning_effort)? {
        body.insert(
            "reasoning_effort".to_owned(),
            Value::String(effort.to_owned()),
        );
    }
    if let Some(max_output_tokens) = request.max_output_tokens {
        body.insert(
            "max_completion_tokens".to_owned(),
            Value::from(max_output_tokens),
        );
    }
    Ok(Value::Object(body))
}

fn normalize_openai_responses_effort(
    effort: Option<&str>,
) -> Result<Option<&'static str>, SingleTurnFailure> {
    let Some(raw) = effort.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    match raw.to_ascii_lowercase().as_str() {
        "none" => Ok(None),
        "low" => Ok(Some("low")),
        "medium" => Ok(Some("medium")),
        "high" => Ok(Some("high")),
        "xhigh" | "max" => Ok(Some("xhigh")),
        other => Err(SingleTurnFailure::new(
            AiError::Configuration(format!(
                "OpenAI Responses API 不支持的 reasoning_effort：{other}"
            )),
            false,
        )),
    }
}

fn normalize_openai_chat_effort(
    effort: Option<&str>,
) -> Result<Option<&'static str>, SingleTurnFailure> {
    let Some(raw) = effort.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    match raw.to_ascii_lowercase().as_str() {
        "none" => Ok(None),
        "low" => Ok(Some("low")),
        "medium" => Ok(Some("medium")),
        "high" | "xhigh" | "max" => Ok(Some("high")),
        other => Err(SingleTurnFailure::new(
            AiError::Configuration(format!(
                "OpenAI Chat Completions API 不支持的 reasoning_effort：{other}"
            )),
            false,
        )),
    }
}

fn map_anthropic_thinking_budget(effort: Option<&str>) -> Result<Option<u32>, SingleTurnFailure> {
    let Some(raw) = effort.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    match raw.to_ascii_lowercase().as_str() {
        "none" => Ok(None),
        "low" => Ok(Some(1_024)),
        "medium" => Ok(Some(2_048)),
        "high" => Ok(Some(4_096)),
        "max" => Ok(Some(8_192)),
        other => Err(SingleTurnFailure::new(
            AiError::Configuration(format!(
                "Anthropic Messages API 不支持的 reasoning_effort：{other}"
            )),
            false,
        )),
    }
}

fn push_anthropic_blocks(
    merged: &mut Vec<(&'static str, Vec<Value>)>,
    role: &'static str,
    blocks: Vec<Value>,
) {
    if blocks.is_empty() {
        return;
    }
    if let Some((last_role, last_blocks)) = merged.last_mut()
        && *last_role == role
    {
        last_blocks.extend(blocks);
    } else {
        merged.push((role, blocks));
    }
}

fn anthropic_image_block(image: &ImageInput) -> Value {
    serde_json::json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": image.media_type(),
            "data": image.base64_data()
        }
    })
}

fn convert_anthropic_message(
    message: &TurnMessage,
    system_parts: &mut Vec<String>,
    merged: &mut Vec<(&'static str, Vec<Value>)>,
) {
    match message.role {
        TurnRole::System => {
            if !message.text.trim().is_empty() {
                system_parts.push(message.text.clone());
            }
        }
        TurnRole::User => {
            let mut blocks =
                Vec::with_capacity(message.images.len() + usize::from(!message.text.is_empty()));
            if !message.text.is_empty() {
                blocks.push(serde_json::json!({ "type": "text", "text": message.text }));
            }
            for image in &message.images {
                blocks.push(anthropic_image_block(image));
            }
            push_anthropic_blocks(merged, "user", blocks);
        }
        TurnRole::Assistant => {
            let mut blocks = Vec::with_capacity(
                message.tool_calls.len() + usize::from(!message.text.is_empty()),
            );
            if !message.text.is_empty() {
                blocks.push(serde_json::json!({ "type": "text", "text": message.text }));
            }
            for call in &message.tool_calls {
                blocks.push(serde_json::json!({
                    "type": "tool_use",
                    "id": call.id,
                    "name": call.name,
                    "input": call.arguments
                }));
            }
            push_anthropic_blocks(merged, "assistant", blocks);
        }
        TurnRole::Tool => {
            let mut blocks = Vec::with_capacity(
                message.tool_results.len()
                    + message.images.len()
                    + usize::from(!message.text.is_empty()),
            );
            for result in &message.tool_results {
                blocks.push(serde_json::json!({
                    "type": "tool_result",
                    "tool_use_id": result.call_id,
                    "content": result.content,
                    "is_error": result.is_error
                }));
            }
            if !message.text.is_empty() {
                blocks.push(serde_json::json!({ "type": "text", "text": message.text }));
            }
            for image in &message.images {
                blocks.push(anthropic_image_block(image));
            }
            push_anthropic_blocks(merged, "user", blocks);
        }
    }
}

fn build_anthropic_body(
    model: &str,
    request: &SingleTurnRequest<'_>,
) -> Result<Value, SingleTurnFailure> {
    let mut system_parts = Vec::new();
    let mut merged: Vec<(&'static str, Vec<Value>)> = Vec::new();

    for message in request.messages {
        convert_anthropic_message(message, &mut system_parts, &mut merged);
    }

    if merged.is_empty() {
        return Err(SingleTurnFailure::new(
            AiError::Configuration("Anthropic 请求至少需要一条有效的非系统消息".to_owned()),
            false,
        ));
    }
    if merged[0].0 != "user" {
        return Err(SingleTurnFailure::new(
            AiError::Configuration(
                "Anthropic 请求首条非系统消息角色必须为 user（不可直接以 assistant 开头）"
                    .to_owned(),
            ),
            false,
        ));
    }

    let messages: Vec<Value> = merged
        .into_iter()
        .map(|(role, content)| serde_json::json!({ "role": role, "content": content }))
        .collect();

    let mut max_tokens = request
        .max_output_tokens
        .filter(|&value| value > 0)
        .unwrap_or(DEFAULT_ANTHROPIC_MAX_TOKENS);
    let thinking_budget = map_anthropic_thinking_budget(request.reasoning_effort)?;

    let mut body = serde_json::Map::new();
    body.insert("model".to_owned(), Value::String(model.to_owned()));
    if !system_parts.is_empty() {
        body.insert(
            "system".to_owned(),
            Value::String(system_parts.join("\n\n")),
        );
    }
    body.insert("messages".to_owned(), Value::Array(messages));
    if !request.tools.is_empty() {
        body.insert(
            "tools".to_owned(),
            Value::Array(anthropic_tools(request.tools)),
        );
    }
    if let Some(budget_tokens) = thinking_budget {
        max_tokens =
            max_tokens.max(budget_tokens.saturating_add(ANTHROPIC_THINKING_OUTPUT_HEADROOM));
        body.insert(
            "thinking".to_owned(),
            serde_json::json!({
                "type": "enabled",
                "budget_tokens": budget_tokens
            }),
        );
    }
    body.insert("max_tokens".to_owned(), Value::from(max_tokens));
    Ok(Value::Object(body))
}

fn anthropic_tools(tools: &[ToolDefinition]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            serde_json::json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.parameters
            })
        })
        .collect()
}

fn parse_anthropic_content(
    content: &[Value],
) -> Result<(Option<String>, Vec<ToolCall>), SingleTurnFailure> {
    let mut text_parts = Vec::new();
    let mut tool_calls = Vec::new();

    for block in content {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    text_parts.push(text);
                }
            }
            Some("tool_use") => {
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        SingleTurnFailure::new(
                            AiError::Protocol("Anthropic tool_use 块缺少 id".to_owned()),
                            false,
                        )
                    })?
                    .to_owned();
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        SingleTurnFailure::new(
                            AiError::Protocol("Anthropic tool_use 块缺少 name".to_owned()),
                            false,
                        )
                    })?
                    .to_owned();
                let arguments = block
                    .get("input")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}));
                tool_calls.push(ToolCall {
                    id,
                    name,
                    arguments,
                });
            }
            // 严禁将 thinking / redacted_thinking 暴露到可见文本或历史中。
            Some("thinking" | "redacted_thinking" | _) | None => {}
        }
    }

    let joined = text_parts.join("\n");
    let text = (!joined.trim().is_empty()).then_some(joined);
    Ok((text, tool_calls))
}

fn parse_anthropic_usage(usage: AnthropicUsage) -> Option<TokenUsage> {
    if usage.input_tokens.is_none()
        && usage.output_tokens.is_none()
        && usage.cache_read_input_tokens.is_none()
        && usage.cache_creation_input_tokens.is_none()
    {
        return None;
    }
    let raw_input = usage.input_tokens.unwrap_or(0);
    let cache_read = usage.cache_read_input_tokens.unwrap_or(0);
    let cache_creation = usage.cache_creation_input_tokens.unwrap_or(0);
    let total_input = raw_input
        .saturating_add(cache_read)
        .saturating_add(cache_creation);

    Some(TokenUsage {
        input_tokens: saturating_u64_to_u32(total_input),
        output_tokens: saturating_u64_to_u32(usage.output_tokens.unwrap_or(0)),
        cached_input_tokens: saturating_u64_to_u32(cache_read),
        cache_creation_input_tokens: saturating_u64_to_u32(cache_creation),
        reported_by_provider: true,
    })
}

fn parse_responses_usage(usage: ResponsesUsage) -> Option<TokenUsage> {
    if usage.input_tokens.is_none() && usage.output_tokens.is_none() {
        return None;
    }
    let cached = usage
        .input_tokens_details
        .and_then(|details| details.cached_tokens)
        .unwrap_or(0);
    Some(TokenUsage {
        input_tokens: saturating_u64_to_u32(usage.input_tokens.unwrap_or(0)),
        output_tokens: saturating_u64_to_u32(usage.output_tokens.unwrap_or(0)),
        cached_input_tokens: saturating_u64_to_u32(cached),
        cache_creation_input_tokens: 0,
        reported_by_provider: true,
    })
}

fn parse_chat_usage(usage: ChatUsage) -> Option<TokenUsage> {
    if usage.prompt_tokens.is_none() && usage.completion_tokens.is_none() {
        return None;
    }
    let cached = usage
        .prompt_tokens_details
        .and_then(|details| details.cached_tokens)
        .unwrap_or(0);
    Some(TokenUsage {
        input_tokens: saturating_u64_to_u32(usage.prompt_tokens.unwrap_or(0)),
        output_tokens: saturating_u64_to_u32(usage.completion_tokens.unwrap_or(0)),
        cached_input_tokens: saturating_u64_to_u32(cached),
        cache_creation_input_tokens: 0,
        reported_by_provider: true,
    })
}

fn saturating_u64_to_u32(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn classify_send_error(error: &reqwest::Error) -> SingleTurnFailure {
    if error.is_timeout() {
        return SingleTurnFailure::new(AiError::Timeout(error.to_string()), false);
    }
    if error.is_connect() {
        return SingleTurnFailure::new(AiError::Protocol(error.to_string()), false);
    }
    SingleTurnFailure::new(AiError::StreamInterrupted(error.to_string()), false)
}

fn classify_body_error(error: &reqwest::Error) -> SingleTurnFailure {
    if error.is_timeout() {
        return SingleTurnFailure::new(AiError::Timeout(error.to_string()), false);
    }
    SingleTurnFailure::new(AiError::StreamInterrupted(error.to_string()), false)
}

fn classify_http_status(
    operation: &str,
    status: StatusCode,
    allow_status_fallback: bool,
) -> SingleTurnFailure {
    let api_name = match operation {
        "responses" => "Responses API",
        "messages" => "Anthropic Messages",
        _ => "Chat Completions",
    };
    SingleTurnFailure::new(
        AiError::HttpStatus {
            status: status.as_u16(),
            message: format!("{api_name} 返回 HTTP {status}"),
        },
        allow_status_fallback && protocol_fallback_status(status),
    )
}

fn parse_json_failure(api_name: &str, error: &serde_json::Error) -> SingleTurnFailure {
    if error.is_eof() {
        return SingleTurnFailure::new(
            AiError::StreamInterrupted(format!("{api_name} 响应流提前中断：{error}")),
            false,
        );
    }
    SingleTurnFailure::new(
        AiError::Protocol(format!("{api_name} 响应解析失败：{error}")),
        false,
    )
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };

    use axum::{Json, Router, http::StatusCode, routing::post};
    use tokio::net::TcpListener;

    use super::*;
    use crate::{AiClientConfig, ImageDetail, MAX_IMAGES_PER_REQUEST};

    async fn spawn_mock_server(router: Router) -> String {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("本地端口应可绑定");
        let addr = listener.local_addr().expect("本地地址应可读");
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        format!("http://{addr}/v1")
    }

    fn sample_image(detail: ImageDetail) -> ImageInput {
        ImageInput::from_bytes("image/png", &[0x89, 0x50, 0x4E, 0x47])
            .expect("测试 PNG 应合法")
            .with_detail(detail)
    }

    #[test]
    fn turn_message_debug_never_leaks_image_base64() {
        let image = ImageInput::from_bytes("image/webp", b"secret-single-turn-image-payload")
            .expect("测试图片应合法");
        let message = TurnMessage {
            role: TurnRole::User,
            text: "请查看故障截图".to_owned(),
            images: vec![image.clone()],
            tool_calls: Vec::new(),
            tool_results: Vec::new(),
        };
        let debug = format!("{message:?}");
        assert!(!debug.contains(image.base64_data()));
        assert!(debug.contains("image/webp"));
    }

    #[tokio::test]
    async fn single_turn_rejects_excessive_images_across_messages_before_http() {
        let client = AiClient::new(AiClientConfig {
            base_url: "http://127.0.0.1:1/v1".to_owned(),
            model: "vision-test".to_owned(),
            bearer_token: "test-token".to_owned(),
            protocol: AiProtocol::Auto,
        })
        .expect("客户端应构造成功");

        let messages = vec![
            TurnMessage {
                role: TurnRole::User,
                text: "第一批截图".to_owned(),
                images: vec![sample_image(ImageDetail::Low); 3],
                tool_calls: Vec::new(),
                tool_results: Vec::new(),
            },
            TurnMessage {
                role: TurnRole::User,
                text: "第二批截图".to_owned(),
                images: vec![sample_image(ImageDetail::High); MAX_IMAGES_PER_REQUEST - 2],
                tool_calls: Vec::new(),
                tool_results: Vec::new(),
            },
        ];
        let err = client
            .complete_single_turn(SingleTurnRequest {
                messages: &messages,
                tools: &[],
                reasoning_effort: None,
                max_output_tokens: None,
            })
            .await
            .expect_err("跨消息图片总数超过上限必须在发包前拒绝");
        assert!(matches!(err, AiError::Configuration(_)));
    }

    #[tokio::test]
    async fn single_turn_responses_returns_tool_calls_and_cached_usage_without_looping() {
        let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
        let store = Arc::clone(&captured);

        let router = Router::new().route(
            "/v1/responses",
            post(move |Json(body): Json<Value>| {
                let store = Arc::clone(&store);
                async move {
                    store.lock().expect("锁不应中毒").push(body);
                    Json(serde_json::json!({
                        "status": "completed",
                        "output": [
                            {
                                "type": "message",
                                "content": [{"type": "output_text", "text": "需要先查目标主机信息"}]
                            },
                            {
                                "type": "function_call",
                                "call_id": "call-resp-1",
                                "name": "remote_action",
                                "arguments": "{\"kind\":\"read_only\",\"tool_name\":\"get_target_info\"}"
                            }
                        ],
                        "usage": {
                            "input_tokens": 1200,
                            "output_tokens": 85,
                            "input_tokens_details": {
                                "cached_tokens": 400
                            }
                        }
                    }))
                }
            }),
        );

        let base_url = spawn_mock_server(router).await;
        let client = AiClient::new(AiClientConfig {
            base_url,
            model: "gpt-4.1".to_owned(),
            bearer_token: "token-resp".to_owned(),
            protocol: AiProtocol::Responses,
        })
        .expect("客户端应构造成功");

        let img = sample_image(ImageDetail::High);
        let messages = vec![
            TurnMessage::text(TurnRole::System, "你是严谨的只读排障助手"),
            TurnMessage {
                role: TurnRole::User,
                text: "请看这张报错截图".to_owned(),
                images: vec![img.clone()],
                tool_calls: Vec::new(),
                tool_results: Vec::new(),
            },
        ];
        let tools = vec![ToolDefinition {
            name: "remote_action".to_owned(),
            description: "执行远端诊断".to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "kind": {"type": "string"},
                    "tool_name": {"type": "string"}
                },
                "required": ["kind", "tool_name"]
            }),
        }];

        let resp = client
            .complete_single_turn(SingleTurnRequest {
                messages: &messages,
                tools: &tools,
                reasoning_effort: Some("medium"),
                max_output_tokens: Some(512),
            })
            .await
            .expect("Responses 单轮调用应成功");

        assert_eq!(resp.text.as_deref(), Some("需要先查目标主机信息"));
        assert_eq!(resp.tool_calls.len(), 1);
        assert_eq!(resp.tool_calls[0].id, "call-resp-1");
        assert_eq!(resp.tool_calls[0].name, "remote_action");
        assert_eq!(resp.tool_calls[0].arguments["tool_name"], "get_target_info");
        assert_eq!(resp.finish_reason, "tool_calls");
        assert_eq!(
            resp.usage,
            Some(TokenUsage {
                input_tokens: 1200,
                output_tokens: 85,
                cached_input_tokens: 400,
                cache_creation_input_tokens: 0,
                reported_by_provider: true,
            })
        );

        // 确保绝不在内部循环第二次请求
        let reqs = captured.lock().expect("锁不应中毒");
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["instructions"], "你是严谨的只读排障助手");
        assert_eq!(reqs[0]["reasoning"]["effort"], "medium");
        assert_eq!(reqs[0]["max_output_tokens"], 512);
        assert_eq!(
            reqs[0]["input"][0]["content"][1]["image_url"],
            img.to_data_url()
        );
    }

    #[tokio::test]
    async fn single_turn_chat_parses_cached_usage_and_tool_history() {
        let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
        let store = Arc::clone(&captured);

        let router = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let store = Arc::clone(&store);
                async move {
                    store.lock().expect("锁不应中毒").push(body);
                    Json(serde_json::json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": {
                                "role": "assistant",
                                "content": "已确认目标主机 8080 端口连通"
                            }
                        }],
                        "usage": {
                            "prompt_tokens": 900,
                            "completion_tokens": 42,
                            "prompt_tokens_details": {
                                "cached_tokens": 300
                            }
                        }
                    }))
                }
            }),
        );

        let base_url = spawn_mock_server(router).await;
        let client = AiClient::new(AiClientConfig {
            base_url,
            model: "gpt-4o-mini".to_owned(),
            bearer_token: "token-chat".to_owned(),
            protocol: AiProtocol::ChatCompletions,
        })
        .expect("客户端应构造成功");

        let messages = vec![
            TurnMessage::text(TurnRole::System, "系统指令"),
            TurnMessage::text(TurnRole::User, "检查端口"),
            TurnMessage {
                role: TurnRole::Assistant,
                text: String::new(),
                images: Vec::new(),
                tool_calls: vec![ToolCall {
                    id: "call-1".to_owned(),
                    name: "test_port".to_owned(),
                    arguments: serde_json::json!({"port": 8080}),
                }],
                tool_results: Vec::new(),
            },
            TurnMessage {
                role: TurnRole::Tool,
                text: String::new(),
                images: Vec::new(),
                tool_calls: Vec::new(),
                tool_results: vec![ToolResult {
                    call_id: "call-1".to_owned(),
                    name: "test_port".to_owned(),
                    content: r#"{"reachable":true}"#.to_owned(),
                    is_error: false,
                }],
            },
        ];

        let resp = client
            .complete_single_turn(SingleTurnRequest {
                messages: &messages,
                tools: &[],
                reasoning_effort: Some("low"),
                max_output_tokens: Some(256),
            })
            .await
            .expect("Chat Completions 单轮调用应成功");

        assert_eq!(resp.text.as_deref(), Some("已确认目标主机 8080 端口连通"));
        assert_eq!(resp.tool_calls, Vec::<ToolCall>::new());
        assert_eq!(resp.finish_reason, "stop");
        assert_eq!(
            resp.usage,
            Some(TokenUsage {
                input_tokens: 900,
                output_tokens: 42,
                cached_input_tokens: 300,
                cache_creation_input_tokens: 0,
                reported_by_provider: true,
            })
        );

        let reqs = captured.lock().expect("锁不应中毒");
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["reasoning_effort"], "low");
        assert_eq!(reqs[0]["max_completion_tokens"], 256);
        assert_eq!(reqs[0]["messages"][2]["tool_calls"][0]["id"], "call-1");
        assert_eq!(reqs[0]["messages"][3]["role"], "tool");
        assert_eq!(reqs[0]["messages"][3]["tool_call_id"], "call-1");
    }

    #[tokio::test]
    async fn single_turn_returns_none_usage_when_provider_omits_it() {
        let router = Router::new()
            .route(
                "/v1/responses",
                post(|| async {
                    Json(serde_json::json!({
                        "status": "completed",
                        "output": [{
                            "type": "message",
                            "content": [{"type": "output_text", "text": "无 usage 的 Responses 回复"}]
                        }]
                    }))
                }),
            )
            .route(
                "/v1/chat/completions",
                post(|| async {
                    Json(serde_json::json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": {
                                "role": "assistant",
                                "content": "无 usage 的 Chat 回复"
                            }
                        }]
                    }))
                }),
            );

        let base_url = spawn_mock_server(router).await;
        let messages = [TurnMessage::text(TurnRole::User, "你好")];

        for protocol in [AiProtocol::Responses, AiProtocol::ChatCompletions] {
            let client = AiClient::new(AiClientConfig {
                base_url: base_url.clone(),
                model: "test-model".to_owned(),
                bearer_token: "token-no-usage".to_owned(),
                protocol,
            })
            .expect("客户端应构造成功");
            let resp = client
                .complete_single_turn(SingleTurnRequest {
                    messages: &messages,
                    tools: &[],
                    reasoning_effort: None,
                    max_output_tokens: None,
                })
                .await
                .expect("缺 usage 响应仍应正常解析");
            assert!(
                resp.usage.is_none(),
                "缺少 usage 字段时绝不可伪造精确结算用量"
            );
        }
    }

    #[tokio::test]
    async fn single_turn_auto_protocol_falls_back_from_responses_to_chat() {
        let resp_hits = Arc::new(Mutex::new(0usize));
        let chat_hits = Arc::new(Mutex::new(0usize));
        let r_hits = Arc::clone(&resp_hits);
        let c_hits = Arc::clone(&chat_hits);

        let router = Router::new()
            .route(
                "/v1/responses",
                post(move || {
                    let r_hits = Arc::clone(&r_hits);
                    async move {
                        *r_hits.lock().expect("锁不应中毒") += 1;
                        (
                            StatusCode::NOT_FOUND,
                            Json(serde_json::json!({"error": "responses not supported"})),
                        )
                    }
                }),
            )
            .route(
                "/v1/chat/completions",
                post(move |Json(body): Json<Value>| {
                    let c_hits = Arc::clone(&c_hits);
                    async move {
                        *c_hits.lock().expect("锁不应中毒") += 1;
                        assert_eq!(body["messages"][0]["content"][1]["type"], "image_url");
                        Json(serde_json::json!({
                            "choices": [{
                                "finish_reason": "tool_calls",
                                "message": {
                                    "role": "assistant",
                                    "content": null,
                                    "tool_calls": [{
                                        "id": "call-fallback-1",
                                        "type": "function",
                                        "function": {
                                            "name": "finish_ticket",
                                            "arguments": "{\"outcome\":\"diagnosed\"}"
                                        }
                                    }]
                                }
                            }],
                            "usage": {
                                "prompt_tokens": 500,
                                "completion_tokens": 25
                            }
                        }))
                    }
                }),
            );

        let base_url = spawn_mock_server(router).await;
        let client = AiClient::new(AiClientConfig {
            base_url,
            model: "fallback-model".to_owned(),
            bearer_token: "token-auto".to_owned(),
            protocol: AiProtocol::Auto,
        })
        .expect("客户端应构造成功");

        let messages = [TurnMessage {
            role: TurnRole::User,
            text: "结合截图判断".to_owned(),
            images: vec![sample_image(ImageDetail::Auto)],
            tool_calls: Vec::new(),
            tool_results: Vec::new(),
        }];

        let resp = client
            .complete_single_turn(SingleTurnRequest {
                messages: &messages,
                tools: &[],
                reasoning_effort: None,
                max_output_tokens: None,
            })
            .await
            .expect("Auto 模式应回退 Chat Completions 成功");

        assert_eq!(*resp_hits.lock().expect("锁不应中毒"), 1);
        assert_eq!(*chat_hits.lock().expect("锁不应中毒"), 1);
        assert_eq!(resp.tool_calls.len(), 1);
        assert_eq!(resp.tool_calls[0].id, "call-fallback-1");
        assert_eq!(resp.finish_reason, "tool_calls");
        assert_eq!(
            resp.usage,
            Some(TokenUsage {
                input_tokens: 500,
                output_tokens: 25,
                cached_input_tokens: 0,
                cache_creation_input_tokens: 0,
                reported_by_provider: true,
            })
        );
    }

    #[tokio::test]
    async fn single_turn_timeout_does_not_fallback_and_reports_timeout_error() {
        let chat_hits = Arc::new(Mutex::new(0usize));
        let c_hits = Arc::clone(&chat_hits);

        let router = Router::new()
            .route(
                "/v1/responses",
                post(|| async {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    Json(serde_json::json!({
                        "status": "completed",
                        "output": [{"type": "message", "content": [{"type": "output_text", "text": "too late"}]}]
                    }))
                }),
            )
            .route(
                "/v1/chat/completions",
                post(move || {
                    let c_hits = Arc::clone(&c_hits);
                    async move {
                        *c_hits.lock().expect("锁不应中毒") += 1;
                        Json(serde_json::json!({"choices": []}))
                    }
                }),
            );

        let base_url = spawn_mock_server(router).await;
        let client = AiClient::with_timeout(
            AiClientConfig {
                base_url,
                model: "slow-model".to_owned(),
                bearer_token: "token-timeout".to_owned(),
                protocol: AiProtocol::Auto,
            },
            Duration::from_millis(60),
        )
        .expect("客户端应构造成功");

        let messages = [TurnMessage::text(TurnRole::User, "超时测试")];
        let err = client
            .complete_single_turn(SingleTurnRequest {
                messages: &messages,
                tools: &[],
                reasoning_effort: None,
                max_output_tokens: None,
            })
            .await
            .expect_err("慢响应应触发 Timeout");

        assert!(matches!(err, AiError::Timeout(_)));
        assert_eq!(
            *chat_hits.lock().expect("锁不应中毒"),
            0,
            "已发车超时的请求绝不可在 Auto 模式下静默回退重发"
        );
    }

    #[test]
    fn ai_protocol_parse_supports_anthropic_aliases() {
        assert_eq!(
            AiProtocol::parse("anthropic").expect("anthropic"),
            AiProtocol::Anthropic
        );
        assert_eq!(
            AiProtocol::parse("claude").expect("claude"),
            AiProtocol::Anthropic
        );
        assert_eq!(
            AiProtocol::parse("CLAUDE").expect("CLAUDE"),
            AiProtocol::Anthropic
        );
    }

    #[test]
    fn anthropic_body_rejects_invalid_sequences() {
        for invalid in [
            Vec::new(),
            vec![TurnMessage::text(TurnRole::System, "系统指令")],
            vec![
                TurnMessage::text(TurnRole::System, "系统指令"),
                TurnMessage::text(TurnRole::Assistant, "先说话"),
            ],
        ] {
            let res = build_anthropic_body(
                "claude-sonnet-test",
                &SingleTurnRequest {
                    messages: &invalid,
                    tools: &[],
                    reasoning_effort: None,
                    max_output_tokens: None,
                },
            );
            assert!(
                matches!(res, Err(failure) if matches!(failure.error, AiError::Configuration(_)))
            );
        }
    }

    #[test]
    fn anthropic_body_merges_adjacent_roles_and_enforces_thinking_headroom() {
        let img = sample_image(ImageDetail::High);
        let messages = vec![
            TurnMessage::text(TurnRole::System, "全局规则"),
            TurnMessage::text(TurnRole::System, "项目规则"),
            TurnMessage::text(TurnRole::User, "开始排查"),
            TurnMessage::text(TurnRole::Assistant, "第一段分析"),
            TurnMessage {
                role: TurnRole::Assistant,
                text: String::new(),
                images: Vec::new(),
                tool_calls: vec![ToolCall {
                    id: "toolu_01".to_owned(),
                    name: "remote_action".to_owned(),
                    arguments: serde_json::json!({"tool_name": "hostname"}),
                }],
                tool_results: Vec::new(),
            },
            TurnMessage {
                role: TurnRole::Tool,
                text: String::new(),
                images: Vec::new(),
                tool_calls: Vec::new(),
                tool_results: vec![ToolResult {
                    call_id: "toolu_01".to_owned(),
                    name: "remote_action".to_owned(),
                    content: "store-pos-01".to_owned(),
                    is_error: false,
                }],
            },
            TurnMessage {
                role: TurnRole::User,
                text: "补充截图给你".to_owned(),
                images: vec![img.clone()],
                tool_calls: Vec::new(),
                tool_results: Vec::new(),
            },
        ];

        let body = build_anthropic_body(
            "claude-sonnet-test",
            &SingleTurnRequest {
                messages: &messages,
                tools: &[],
                reasoning_effort: Some("max"),
                max_output_tokens: Some(1_000),
            },
        )
        .expect("合法对话序列应序列化成功");

        assert_eq!(body["system"], "全局规则\n\n项目规则");
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["thinking"]["budget_tokens"], 8_192);
        assert_eq!(body["max_tokens"], 9_216);

        let serialized_messages = body["messages"].as_array().expect("messages 数组");
        assert_eq!(serialized_messages.len(), 3);
        assert_eq!(serialized_messages[1]["role"], "assistant");
        assert_eq!(serialized_messages[1]["content"][1]["id"], "toolu_01");

        let merged_user = serialized_messages[2]["content"]
            .as_array()
            .expect("user blocks");
        assert_eq!(merged_user.len(), 3);
        assert_eq!(merged_user[0]["tool_use_id"], "toolu_01");
        assert_eq!(merged_user[1]["text"], "补充截图给你");
        assert_eq!(merged_user[2]["source"]["media_type"], "image/png");
        assert_eq!(merged_user[2]["source"]["data"], img.base64_data());
    }

    #[test]
    fn openai_reasoning_effort_normalizes_max_and_none_safely() {
        let msgs = [TurnMessage::text(TurnRole::User, "测试难度映射")];

        let resp_max = build_responses_body(
            "gpt-5-mock",
            &SingleTurnRequest {
                messages: &msgs,
                tools: &[],
                reasoning_effort: Some("max"),
                max_output_tokens: None,
            },
        )
        .expect("responses max 映射");
        assert_eq!(resp_max["reasoning"]["effort"], "xhigh");

        let resp_none = build_responses_body(
            "gpt-5-mock",
            &SingleTurnRequest {
                messages: &msgs,
                tools: &[],
                reasoning_effort: Some("none"),
                max_output_tokens: None,
            },
        )
        .expect("responses none 省略");
        assert!(resp_none.get("reasoning").is_none());

        let chat_max = build_chat_body(
            "o3-mock",
            &SingleTurnRequest {
                messages: &msgs,
                tools: &[],
                reasoning_effort: Some("max"),
                max_output_tokens: None,
            },
        )
        .expect("chat max 映射到 high");
        assert_eq!(chat_max["reasoning_effort"], "high");

        let chat_none = build_chat_body(
            "o3-mock",
            &SingleTurnRequest {
                messages: &msgs,
                tools: &[],
                reasoning_effort: Some("none"),
                max_output_tokens: None,
            },
        )
        .expect("chat none 省略");
        assert!(chat_none.get("reasoning_effort").is_none());
    }

    type CapturedAnthropicHeaders =
        Arc<Mutex<Vec<(Option<String>, Option<String>, Option<String>)>>>;

    fn mock_anthropic_router(
        captured_headers: CapturedAnthropicHeaders,
        captured_bodies: Arc<Mutex<Vec<Value>>>,
    ) -> Router {
        Router::new().route(
            "/v1/messages",
            post(
                move |headers: axum::http::HeaderMap, Json(body): Json<Value>| {
                    let h_store = Arc::clone(&captured_headers);
                    let b_store = Arc::clone(&captured_bodies);
                    async move {
                        let api_key = headers
                            .get("x-api-key")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        let version = headers
                            .get("anthropic-version")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        let auth = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        h_store
                            .lock()
                            .expect("锁不应中毒")
                            .push((api_key, version, auth));
                        b_store.lock().expect("锁不应中毒").push(body);

                        Json(serde_json::json!({
                            "id": "msg_mock_01",
                            "type": "message",
                            "role": "assistant",
                            "stop_reason": "tool_use",
                            "content": [
                                { "type": "thinking", "thinking": "INTERNAL_SECRET_CHAIN_OF_THOUGHT_MUST_NOT_LEAK" },
                                { "type": "redacted_thinking", "data": "REDACTED_SECRET_THINKING_PAYLOAD" },
                                { "type": "text", "text": "我将先执行只读主机信息检查。" },
                                {
                                    "type": "tool_use",
                                    "id": "toolu_mock_01",
                                    "name": "remote_action",
                                    "input": { "kind": "read_only", "tool_name": "get_target_info" }
                                }
                            ],
                            "usage": {
                                "input_tokens": 200,
                                "output_tokens": 90,
                                "cache_read_input_tokens": 1000,
                                "cache_creation_input_tokens": 500
                            }
                        }))
                    }
                },
            ),
        )
    }

    #[tokio::test]
    async fn single_turn_anthropic_verifies_headers_isolates_thinking_and_normalizes_usage() {
        let captured_headers: CapturedAnthropicHeaders = Arc::new(Mutex::new(Vec::new()));
        let captured_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
        let router =
            mock_anthropic_router(Arc::clone(&captured_headers), Arc::clone(&captured_bodies));

        let base_url = spawn_mock_server(router).await;
        let dummy_key = "dummy-anthropic-model-key";
        let client = AiClient::new(AiClientConfig {
            base_url,
            model: "claude-3-7-sonnet-mock".to_owned(),
            bearer_token: dummy_key.to_owned(),
            protocol: AiProtocol::Anthropic,
        })
        .expect("Anthropic 客户端构造应成功");

        let img = sample_image(ImageDetail::High);
        let messages = vec![
            TurnMessage::text(TurnRole::System, "只读诊断系统提示"),
            TurnMessage {
                role: TurnRole::User,
                text: "请根据截图排查".to_owned(),
                images: vec![img],
                tool_calls: Vec::new(),
                tool_results: Vec::new(),
            },
        ];
        let tools = vec![ToolDefinition {
            name: "remote_action".to_owned(),
            description: "执行只读诊断".to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "tool_name": { "type": "string" } }
            }),
        }];

        let resp = client
            .complete_single_turn(SingleTurnRequest {
                messages: &messages,
                tools: &tools,
                reasoning_effort: Some("high"),
                max_output_tokens: Some(2_048),
            })
            .await
            .expect("Anthropic 单轮调用应成功");

        let headers = captured_headers.lock().expect("锁不应中毒");
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].0.as_deref(), Some(dummy_key));
        assert_eq!(headers[0].1.as_deref(), Some("2023-06-01"));
        assert!(
            headers[0].2.is_none(),
            "Anthropic 协议不得发送多余 Authorization 头"
        );

        let bodies = captured_bodies.lock().expect("锁不应中毒");
        assert_eq!(bodies[0]["system"], "只读诊断系统提示");
        assert_eq!(bodies[0]["thinking"]["budget_tokens"], 4_096);
        assert_eq!(bodies[0]["max_tokens"], 5_120);
        assert!(bodies[0]["tools"][0].get("input_schema").is_some());

        let visible = resp.text.as_deref().expect("应有可见文本");
        assert_eq!(visible, "我将先执行只读主机信息检查。");
        assert!(!visible.contains("INTERNAL_SECRET_CHAIN_OF_THOUGHT"));
        assert!(!visible.contains("REDACTED_SECRET_THINKING_PAYLOAD"));
        assert_eq!(resp.tool_calls[0].id, "toolu_mock_01");
        assert_eq!(resp.finish_reason, "tool_calls");
        assert_eq!(
            resp.usage,
            Some(TokenUsage {
                input_tokens: 1_700,
                output_tokens: 90,
                cached_input_tokens: 1_000,
                cache_creation_input_tokens: 500,
                reported_by_provider: true,
            })
        );
    }
}
