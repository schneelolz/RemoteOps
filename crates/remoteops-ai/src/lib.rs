//! `RemoteOps` 壳子共用的 `OpenAI` 兼容 Agent 客户端。
#![allow(clippy::missing_errors_doc)]

mod image;
mod single_turn;

use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
    time::Duration,
};

use async_trait::async_trait;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

pub use image::{
    ImageDetail, ImageInput, MAX_IMAGE_BYTES, MAX_IMAGES_PER_REQUEST, SUPPORTED_IMAGE_MIME_TYPES,
};
pub use single_turn::{
    SingleTurnRequest, SingleTurnResponse, TokenUsage, ToolResult, TurnMessage, TurnRole,
};

const DEFAULT_MAX_TOOL_ROUNDS: usize = 8;

/// 支持的模型接口协议。
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AiProtocol {
    /// 先尝试 `OpenAI` Responses API，不兼容时回退 Chat Completions（绝不自动跨供应商回退到 Anthropic）。
    #[default]
    Auto,
    /// `OpenAI` Responses API。
    Responses,
    /// `OpenAI` Chat Completions API。
    ChatCompletions,
    /// 原生 `Anthropic` Messages API（`/v1/messages`）。
    Anthropic,
}

impl AiProtocol {
    /// 解析命令行或配置文件中的协议名称。
    pub fn parse(value: &str) -> Result<Self, AiError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "responses" => Ok(Self::Responses),
            "chat" | "chat_completions" | "chat-completions" => Ok(Self::ChatCompletions),
            "anthropic" | "claude" => Ok(Self::Anthropic),
            _ => Err(AiError::Configuration(
                "AI 协议必须是 auto、responses、chat 或 anthropic".to_owned(),
            )),
        }
    }

    fn from_codex_wire_api(value: Option<&str>) -> Self {
        value
            .map_or(Ok(Self::Auto), Self::parse)
            .unwrap_or(Self::Auto)
    }
}

/// AI 客户端运行配置。
#[derive(Clone)]
pub struct AiClientConfig {
    /// API 基础地址，通常以 `/v1` 结尾。
    pub base_url: String,
    /// 模型名称。
    pub model: String,
    /// Bearer Token。
    pub bearer_token: String,
    /// 调用协议。
    pub protocol: AiProtocol,
}

impl AiClientConfig {
    /// 校验并规范化配置。
    pub fn normalized(mut self) -> Result<Self, AiError> {
        self.base_url = self.base_url.trim().trim_end_matches('/').to_owned();
        self.model = self.model.trim().to_owned();
        self.bearer_token = self.bearer_token.trim().to_owned();
        if !self.base_url.starts_with("http://") && !self.base_url.starts_with("https://") {
            return Err(AiError::Configuration(
                "AI 服务地址必须以 http:// 或 https:// 开头".to_owned(),
            ));
        }
        if self.model.is_empty() {
            return Err(AiError::Configuration("AI 模型名称不能为空".to_owned()));
        }
        if self.bearer_token.is_empty() {
            return Err(AiError::Configuration(
                "AI Bearer Token 不能为空".to_owned(),
            ));
        }
        Ok(self)
    }
}

impl std::fmt::Debug for AiClientConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AiClientConfig")
            .field(
                "base_url",
                &redact_secret(&self.base_url, &self.bearer_token),
            )
            .field("model", &self.model)
            .field("bearer_token", &"[已隐藏]")
            .field("protocol", &self.protocol)
            .finish()
    }
}

/// 一轮已经完成的对话。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConversationTurn {
    /// 用户输入。
    pub user: String,
    /// 该轮用户附带的图片列表。
    pub images: Vec<ImageInput>,
    /// AI 最终回答。
    pub assistant: String,
}

impl ConversationTurn {
    /// 构造纯文本历史对话轮次。
    #[must_use]
    pub fn text(user: impl Into<String>, assistant: impl Into<String>) -> Self {
        Self {
            user: user.into(),
            images: Vec::new(),
            assistant: assistant.into(),
        }
    }

    /// 构造包含用户图片的历史对话轮次。
    #[must_use]
    pub fn with_images(
        user: impl Into<String>,
        images: Vec<ImageInput>,
        assistant: impl Into<String>,
    ) -> Self {
        Self {
            user: user.into(),
            images,
            assistant: assistant.into(),
        }
    }
}

/// 提供给模型的函数工具定义。
#[derive(Clone, Debug)]
pub struct ToolDefinition {
    /// 工具名称。
    pub name: String,
    /// 工具用途。
    pub description: String,
    /// JSON Schema 参数定义。
    pub parameters: Value,
}

/// 模型请求执行的一次工具调用。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolCall {
    /// 协议返回的调用标识。
    pub id: String,
    /// 工具名称。
    pub name: String,
    /// 已解析的 JSON 参数。
    pub arguments: Value,
}

/// 一次 Agent 对话请求。
#[derive(Clone, Debug)]
pub struct AgentRequest<'a> {
    /// 系统级行为约束。
    pub instructions: &'a str,
    /// 已完成的短期对话历史。
    pub history: &'a [ConversationTurn],
    /// 当前用户目标。
    pub prompt: &'a str,
    /// 本轮用户附带的图片列表。
    pub images: &'a [ImageInput],
    /// 本轮允许使用的工具。
    pub tools: &'a [ToolDefinition],
    /// 最大工具往返轮数；零值使用默认值。
    pub max_tool_rounds: usize,
}

impl<'a> AgentRequest<'a> {
    /// 构造纯文本 Agent 请求。
    #[must_use]
    pub const fn new(
        instructions: &'a str,
        history: &'a [ConversationTurn],
        prompt: &'a str,
        tools: &'a [ToolDefinition],
        max_tool_rounds: usize,
    ) -> Self {
        Self {
            instructions,
            history,
            prompt,
            images: &[],
            tools,
            max_tool_rounds,
        }
    }

    /// 为当前请求附加图片列表。
    #[must_use]
    pub const fn with_images(mut self, images: &'a [ImageInput]) -> Self {
        self.images = images;
        self
    }
}

/// 应用壳负责实现的工具执行入口。
#[async_trait]
pub trait ToolExecutor: Send {
    /// 执行一次模型请求的工具调用，并返回可发送给模型的文字结果。
    async fn execute(&mut self, call: &ToolCall) -> Result<String, String>;
}

/// AI 客户端错误。
#[derive(Debug, Error)]
pub enum AiError {
    /// 本地配置无效。
    #[error("AI 配置无效：{0}")]
    Configuration(String),
    /// 接口调用或响应解析失败。
    #[error("AI 调用失败：{0}")]
    Protocol(String),
    /// 工具执行失败。
    #[error("AI 工具执行失败：{0}")]
    Tool(String),
    /// 请求发出后等待上游响应超时（难以确认上游是否已计费）。
    #[error("AI 请求超时：{0}")]
    Timeout(String),
    /// 请求发出后传输连接或响应流异常中断（难以确认上游是否已计费）。
    #[error("AI 响应流中断：{0}")]
    StreamInterrupted(String),
    /// 上游返回非 2xx HTTP 状态码。
    #[error("AI 接口返回 HTTP {status}：{message}")]
    HttpStatus {
        /// HTTP 状态码。
        status: u16,
        /// 脱敏后的错误说明。
        message: String,
    },
}

#[derive(Debug)]
struct ProtocolError {
    message: String,
    fallback_allowed: bool,
}

impl ProtocolError {
    fn new(message: impl Into<String>, fallback_allowed: bool) -> Self {
        Self {
            message: message.into(),
            fallback_allowed,
        }
    }
}

/// 支持函数工具循环的 `OpenAI` 兼容客户端。
pub struct AiClient {
    http: Client,
    config: AiClientConfig,
}

impl AiClient {
    /// 创建客户端并校验配置（使用默认 2 分钟单次请求超时）。
    pub fn new(config: AiClientConfig) -> Result<Self, AiError> {
        Self::with_timeout(config, Duration::from_mins(2))
    }

    /// 创建带有显式单次 HTTP 请求超时的客户端并校验配置。
    pub fn with_timeout(
        config: AiClientConfig,
        request_timeout: Duration,
    ) -> Result<Self, AiError> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        Ok(Self {
            http: Client::builder()
                .timeout(request_timeout)
                .build()
                .map_err(|error| AiError::Configuration(error.to_string()))?,
            config: config.normalized()?,
        })
    }

    /// 返回不含 Token 的模型和协议摘要。
    #[must_use]
    pub fn description(&self) -> String {
        format!("{} · {:?}", self.config.model, self.config.protocol)
    }

    /// 运行一轮可以多次调用工具的 Agent 对话。
    pub async fn complete_with_tools<E: ToolExecutor>(
        &self,
        request: AgentRequest<'_>,
        executor: &mut E,
    ) -> Result<String, AiError> {
        validate_request_images(&request)?;
        let max_rounds = if request.max_tool_rounds == 0 {
            DEFAULT_MAX_TOOL_ROUNDS
        } else {
            request.max_tool_rounds.clamp(1, 16)
        };
        let result = match self.config.protocol {
            AiProtocol::Responses => {
                self.complete_responses(&request, executor, max_rounds)
                    .await
            }
            AiProtocol::ChatCompletions => self.complete_chat(&request, executor, max_rounds).await,
            AiProtocol::Auto => {
                match self
                    .complete_responses(&request, executor, max_rounds)
                    .await
                {
                    Ok(answer) => Ok(answer),
                    Err(error) if error.fallback_allowed => {
                        self.complete_chat(&request, executor, max_rounds).await
                    }
                    Err(error) => Err(error),
                }
            }
            AiProtocol::Anthropic => Err(ProtocolError::new(
                "Anthropic 协议当前仅支持单轮调用 complete_single_turn",
                false,
            )),
        };
        result.map_err(|error| AiError::Protocol(self.redact_error(&error.message)))
    }

    async fn complete_chat<E: ToolExecutor>(
        &self,
        request: &AgentRequest<'_>,
        executor: &mut E,
        max_rounds: usize,
    ) -> Result<String, ProtocolError> {
        let mut messages = chat_messages(request);
        let tools = chat_tools(request.tools);
        for _ in 0..max_rounds {
            let response = self
                .http
                .post(api_endpoint(&self.config.base_url, "chat/completions"))
                .bearer_auth(&self.config.bearer_token)
                .json(&serde_json::json!({
                    "model": self.config.model,
                    "messages": messages,
                    "tools": tools,
                    "tool_choice": "auto"
                }))
                .send()
                .await
                .map_err(|error| ProtocolError::new(error.to_string(), false))?;
            let status = response.status();
            if !status.is_success() {
                return Err(ProtocolError::new(
                    format!("Chat Completions 返回 HTTP {status}"),
                    false,
                ));
            }
            let response = response
                .json::<ChatResponse>()
                .await
                .map_err(|error| ProtocolError::new(format!("响应解析失败：{error}"), false))?;
            let message = response
                .choices
                .into_iter()
                .next()
                .map(|choice| choice.message)
                .ok_or_else(|| ProtocolError::new("接口没有返回候选回答", false))?;
            let calls = message.tool_calls.clone().unwrap_or_default();
            if calls.is_empty() {
                return message
                    .content
                    .and_then(ChatMessageContent::into_non_empty_text)
                    .ok_or_else(|| ProtocolError::new("接口没有返回文字回答", false));
            }
            messages.push(message);
            for call in calls {
                let arguments = serde_json::from_str(&call.function.arguments)
                    .map_err(|error| ProtocolError::new(format!("工具参数无效：{error}"), false))?;
                let result = executor
                    .execute(&ToolCall {
                        id: call.id.clone(),
                        name: call.function.name,
                        arguments,
                    })
                    .await
                    .map_err(|error| ProtocolError::new(error, false))?;
                messages.push(ChatMessage {
                    role: "tool".to_owned(),
                    content: Some(ChatMessageContent::Text(result)),
                    tool_calls: None,
                    tool_call_id: Some(call.id),
                });
            }
        }
        Err(ProtocolError::new("工具调用超过最大轮数", false))
    }

    async fn complete_responses<E: ToolExecutor>(
        &self,
        request: &AgentRequest<'_>,
        executor: &mut E,
        max_rounds: usize,
    ) -> Result<String, ProtocolError> {
        let mut input = responses_conversation(request);
        let tools = responses_tools(request.tools);
        let mut tool_was_executed = false;
        for _ in 0..max_rounds {
            let response = self
                .http
                .post(api_endpoint(&self.config.base_url, "responses"))
                .bearer_auth(&self.config.bearer_token)
                .json(&serde_json::json!({
                    "model": self.config.model,
                    "instructions": request.instructions,
                    "input": input,
                    "tools": tools,
                    "tool_choice": "auto"
                }))
                .send()
                .await
                .map_err(|error| ProtocolError::new(error.to_string(), false))?;
            let status = response.status();
            if !status.is_success() {
                return Err(ProtocolError::new(
                    format!("Responses API 返回 HTTP {status}"),
                    !tool_was_executed && protocol_fallback_status(status),
                ));
            }
            let response = response
                .json::<ResponsesResponse>()
                .await
                .map_err(|error| ProtocolError::new(format!("响应解析失败：{error}"), false))?;
            let calls = responses_tool_calls(&response.output)?;
            if calls.is_empty() {
                let text = responses_text(&response.output);
                if text.trim().is_empty() {
                    return Err(ProtocolError::new(
                        "接口没有返回文字回答",
                        !tool_was_executed,
                    ));
                }
                return Ok(text);
            }
            input.extend(response.output);
            for call in calls {
                tool_was_executed = true;
                let result = executor
                    .execute(&call)
                    .await
                    .map_err(|error| ProtocolError::new(error, false))?;
                input.push(serde_json::json!({
                    "type": "function_call_output",
                    "call_id": call.id,
                    "output": result
                }));
            }
        }
        Err(ProtocolError::new("工具调用超过最大轮数", false))
    }

    fn redact_error(&self, message: &str) -> String {
        redact_secret(message, &self.config.bearer_token)
    }
}

/// 从 Codex 当前 Provider 配置中读取模型、地址、协议和 Token。
pub fn import_from_codex(explicit_path: Option<&Path>) -> Result<AiClientConfig, AiError> {
    let path = explicit_path
        .map(Path::to_path_buf)
        .or_else(|| {
            codex_config_candidates()
                .into_iter()
                .find(|candidate| candidate.is_file())
        })
        .ok_or_else(|| AiError::Configuration("未找到 Codex 配置文件".to_owned()))?;
    let text = std::fs::read_to_string(&path).map_err(|error| {
        AiError::Configuration(format!("无法读取 Codex 配置 {}：{error}", path.display()))
    })?;
    let config = toml::from_str::<CodexConfig>(&text)
        .map_err(|_| AiError::Configuration(format!("Codex 配置格式无效：{}", path.display())))?;
    let provider_name = config
        .model_provider
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AiError::Configuration("Codex 配置未指定 model_provider".to_owned()))?;
    let provider = config.model_providers.get(provider_name).ok_or_else(|| {
        AiError::Configuration(format!(
            "Codex 配置中不存在 model_providers.{provider_name}"
        ))
    })?;
    AiClientConfig {
        base_url: provider.base_url.clone().unwrap_or_default(),
        model: config.model.unwrap_or_default(),
        bearer_token: provider
            .experimental_bearer_token
            .clone()
            .unwrap_or_default(),
        protocol: AiProtocol::from_codex_wire_api(provider.wire_api.as_deref()),
    }
    .normalized()
}

fn codex_config_candidates() -> Vec<PathBuf> {
    let mut paths = vec![PathBuf::from(r"C:\Codex\.codex\config.toml")];
    if let Some(codex_home) = env::var_os("CODEX_HOME") {
        paths.push(PathBuf::from(codex_home).join("config.toml"));
    }
    if let Some(user_profile) = env::var_os("USERPROFILE") {
        paths.push(
            PathBuf::from(user_profile)
                .join(".codex")
                .join("config.toml"),
        );
    }
    paths.dedup();
    paths
}

fn api_endpoint(base_url: &str, operation: &str) -> String {
    format!("{}/{}", base_url.trim_end_matches('/'), operation)
}

fn protocol_fallback_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 400 | 404 | 405 | 422)
}

fn redact_secret(value: &str, secret: &str) -> String {
    if secret.is_empty() {
        value.to_owned()
    } else {
        value.replace(secret, "[已隐藏]")
    }
}

fn validate_request_images(request: &AgentRequest<'_>) -> Result<(), AiError> {
    let history_images = request
        .history
        .iter()
        .try_fold(0usize, |acc, turn| acc.checked_add(turn.images.len()))
        .ok_or_else(|| AiError::Configuration("单次请求图片数量超出范围".to_owned()))?;
    let total_images = history_images
        .checked_add(request.images.len())
        .ok_or_else(|| AiError::Configuration("单次请求图片数量超出范围".to_owned()))?;
    image::validate_image_count(total_images)
}

fn chat_messages(request: &AgentRequest<'_>) -> Vec<ChatMessage> {
    let mut messages = vec![ChatMessage::plain("system", request.instructions)];
    for turn in request.history {
        messages.push(ChatMessage::user_with_images(&turn.user, &turn.images));
        messages.push(ChatMessage::plain("assistant", &turn.assistant));
    }
    messages.push(ChatMessage::user_with_images(
        request.prompt,
        request.images,
    ));
    messages
}

fn responses_conversation(request: &AgentRequest<'_>) -> Vec<Value> {
    let mut input = Vec::new();
    for turn in request.history {
        input.push(responses_user_item(&turn.user, &turn.images));
        input.push(serde_json::json!({"role": "assistant", "content": turn.assistant}));
    }
    input.push(responses_user_item(request.prompt, request.images));
    input
}

fn responses_user_item(text: &str, images: &[ImageInput]) -> Value {
    if images.is_empty() {
        return serde_json::json!({"role": "user", "content": text});
    }
    let mut content = Vec::with_capacity(images.len() + usize::from(!text.is_empty()));
    if !text.is_empty() {
        content.push(serde_json::json!({
            "type": "input_text",
            "text": text
        }));
    }
    for image in images {
        content.push(serde_json::json!({
            "type": "input_image",
            "image_url": image.to_data_url(),
            "detail": image.detail().as_str()
        }));
    }
    serde_json::json!({
        "type": "message",
        "role": "user",
        "content": content
    })
}

fn chat_tools(tools: &[ToolDefinition]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters
                }
            })
        })
        .collect()
}

fn responses_tools(tools: &[ToolDefinition]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            serde_json::json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters,
                "strict": true
            })
        })
        .collect()
}

fn responses_tool_calls(output: &[Value]) -> Result<Vec<ToolCall>, ProtocolError> {
    output
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("function_call"))
        .map(|item| {
            let arguments = item
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            Ok(ToolCall {
                id: item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| ProtocolError::new("Responses 工具调用缺少 call_id", false))?
                    .to_owned(),
                name: item
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ProtocolError::new("Responses 工具调用缺少名称", false))?
                    .to_owned(),
                arguments: serde_json::from_str(arguments)
                    .map_err(|error| ProtocolError::new(format!("工具参数无效：{error}"), false))?,
            })
        })
        .collect()
}

fn responses_text(output: &[Value]) -> String {
    output
        .iter()
        .filter_map(|item| item.get("content").and_then(Value::as_array))
        .flatten()
        .filter(|content| content.get("type").and_then(Value::as_str) == Some("output_text"))
        .filter_map(|content| content.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ChatMessage {
    role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<ChatMessageContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<ChatToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
}

impl ChatMessage {
    fn plain(role: &str, content: &str) -> Self {
        Self {
            role: role.to_owned(),
            content: Some(ChatMessageContent::Text(content.to_owned())),
            tool_calls: None,
            tool_call_id: None,
        }
    }

    fn user_with_images(text: &str, images: &[ImageInput]) -> Self {
        if images.is_empty() {
            return Self::plain("user", text);
        }
        let mut parts = Vec::with_capacity(images.len() + usize::from(!text.is_empty()));
        if !text.is_empty() {
            parts.push(ChatContentPart::Text {
                text: text.to_owned(),
            });
        }
        for image in images {
            parts.push(ChatContentPart::ImageUrl {
                image_url: ChatImageUrl {
                    url: image.to_data_url(),
                    detail: image.detail(),
                },
            });
        }
        Self {
            role: "user".to_owned(),
            content: Some(ChatMessageContent::Parts(parts)),
            tool_calls: None,
            tool_call_id: None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
enum ChatMessageContent {
    Text(String),
    Parts(Vec<ChatContentPart>),
}

impl ChatMessageContent {
    fn into_non_empty_text(self) -> Option<String> {
        match self {
            Self::Text(text) => (!text.trim().is_empty()).then_some(text),
            Self::Parts(parts) => {
                let text = parts
                    .into_iter()
                    .filter_map(|part| match part {
                        ChatContentPart::Text { text } => Some(text),
                        ChatContentPart::ImageUrl { .. } => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                (!text.trim().is_empty()).then_some(text)
            }
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ChatContentPart {
    Text { text: String },
    ImageUrl { image_url: ChatImageUrl },
}

#[derive(Clone, Deserialize, Serialize)]
struct ChatImageUrl {
    url: String,
    detail: ImageDetail,
}

impl std::fmt::Debug for ChatImageUrl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ChatImageUrl")
            .field("url_len", &self.url.len())
            .field("detail", &self.detail)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ChatToolCall {
    id: String,
    function: ChatFunctionCall,
    #[serde(rename = "type", default = "default_tool_type")]
    call_type: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ChatFunctionCall {
    name: String,
    arguments: String,
}

fn default_tool_type() -> String {
    "function".to_owned()
}

#[derive(Debug, Deserialize)]
struct ChatResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatMessage,
}

#[derive(Debug, Deserialize)]
struct ResponsesResponse {
    #[serde(default)]
    output: Vec<Value>,
}

#[derive(Deserialize)]
struct CodexConfig {
    model: Option<String>,
    model_provider: Option<String>,
    #[serde(default)]
    model_providers: BTreeMap<String, CodexProvider>,
}

#[derive(Deserialize)]
struct CodexProvider {
    base_url: Option<String>,
    wire_api: Option<String>,
    experimental_bearer_token: Option<String>,
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
    use tokio::net::TcpListener;

    use super::*;

    struct NoopExecutor;

    #[async_trait]
    impl ToolExecutor for NoopExecutor {
        async fn execute(&mut self, _call: &ToolCall) -> Result<String, String> {
            Ok("ok".to_owned())
        }
    }

    struct RecordingExecutor {
        calls: Vec<ToolCall>,
    }

    #[async_trait]
    impl ToolExecutor for RecordingExecutor {
        async fn execute(&mut self, call: &ToolCall) -> Result<String, String> {
            self.calls.push(call.clone());
            Ok(format!("tool-result:{}", call.name))
        }
    }

    fn sample_image(detail: ImageDetail) -> ImageInput {
        ImageInput::from_bytes("image/png", &[0x89, 0x50, 0x4E, 0x47])
            .expect("测试 PNG 应合法")
            .with_detail(detail)
    }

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

    #[test]
    fn debug_output_never_contains_token() {
        let config = AiClientConfig {
            base_url: "https://example.test/v1?token=secret-value".to_owned(),
            model: "test-model".to_owned(),
            bearer_token: "secret-value".to_owned(),
            protocol: AiProtocol::Responses,
        };
        let debug = format!("{config:?}");
        assert!(!debug.contains("secret-value"));
        assert!(debug.contains("[已隐藏]"));
    }

    #[test]
    fn agent_request_debug_never_leaks_image_base64() {
        let image = ImageInput::from_bytes("image/webp", b"super-secret-frame-bytes")
            .expect("测试图片应合法");
        let history = [ConversationTurn::with_images(
            "历史图",
            vec![image.clone()],
            "历史回答",
        )];
        let current_images = [image.clone()];
        let request =
            AgentRequest::new("system", &history, "看下新图", &[], 4).with_images(&current_images);
        let debug = format!("{request:?}");
        assert!(!debug.contains(image.base64_data()));
        assert!(debug.contains("image/webp"));
        assert!(debug.contains("byte_len: 24"));
    }

    #[test]
    fn responses_output_extracts_tool_calls_and_text() {
        let output = vec![
            serde_json::json!({
                "type": "function_call",
                "call_id": "call-1",
                "name": "read_serial_buffer",
                "arguments": "{\"max_chars\":1000}"
            }),
            serde_json::json!({
                "type": "message",
                "content": [{"type": "output_text", "text": "设备正常"}]
            }),
        ];
        let calls = responses_tool_calls(&output).expect("工具调用应可解析");
        assert_eq!(calls[0].name, "read_serial_buffer");
        assert_eq!(calls[0].arguments["max_chars"], 1000);
        assert_eq!(responses_text(&output), "设备正常");
    }

    #[test]
    fn codex_import_does_not_echo_malformed_secret_source() {
        let path =
            std::env::temp_dir().join(format!("remoteops-ai-invalid-{}.toml", std::process::id()));
        std::fs::write(&path, "experimental_bearer_token = \"secret-never-echo\n")
            .expect("测试配置应可写入");
        let error = import_from_codex(Some(&path)).expect_err("损坏配置必须失败");
        let _ = std::fs::remove_file(path);
        assert!(!error.to_string().contains("secret-never-echo"));
    }

    #[test]
    fn plain_text_serialization_matches_legacy_schema_for_both_protocols() {
        let history = [ConversationTurn::text("上一轮问题", "上一轮回答")];
        let request = AgentRequest::new("你是运维助手", &history, "当前问题", &[], 4);

        let responses_input = responses_conversation(&request);
        assert_eq!(
            serde_json::Value::Array(responses_input),
            serde_json::json!([
                {"role": "user", "content": "上一轮问题"},
                {"role": "assistant", "content": "上一轮回答"},
                {"role": "user", "content": "当前问题"}
            ])
        );

        let chat_payload =
            serde_json::to_value(chat_messages(&request)).expect("Chat 消息应可序列化");
        assert_eq!(
            chat_payload,
            serde_json::json!([
                {"role": "system", "content": "你是运维助手"},
                {"role": "user", "content": "上一轮问题"},
                {"role": "assistant", "content": "上一轮回答"},
                {"role": "user", "content": "当前问题"}
            ])
        );
    }

    #[test]
    fn multimodal_serialization_formats_responses_and_chat_payloads() {
        let history_image = sample_image(ImageDetail::Low);
        let current_image = ImageInput::from_bytes("image/jpeg", &[0xFF, 0xD8, 0xFF])
            .expect("测试 JPEG 应合法")
            .with_detail(ImageDetail::High);
        let history = [ConversationTurn::with_images(
            "之前报错截图",
            vec![history_image.clone()],
            "请重试",
        )];
        let current_images = [current_image.clone()];
        let request = AgentRequest::new("你是视觉运维助手", &history, "现在画面如下", &[], 4)
            .with_images(&current_images);

        let responses_input = responses_conversation(&request);
        assert_eq!(
            serde_json::Value::Array(responses_input),
            serde_json::json!([
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "之前报错截图"},
                        {
                            "type": "input_image",
                            "image_url": history_image.to_data_url(),
                            "detail": "low"
                        }
                    ]
                },
                {"role": "assistant", "content": "请重试"},
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "现在画面如下"},
                        {
                            "type": "input_image",
                            "image_url": current_image.to_data_url(),
                            "detail": "high"
                        }
                    ]
                }
            ])
        );

        let chat_payload =
            serde_json::to_value(chat_messages(&request)).expect("Chat 消息应可序列化");
        assert_eq!(
            chat_payload,
            serde_json::json!([
                {"role": "system", "content": "你是视觉运维助手"},
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "之前报错截图"},
                        {
                            "type": "image_url",
                            "image_url": {
                                "url": history_image.to_data_url(),
                                "detail": "low"
                            }
                        }
                    ]
                },
                {"role": "assistant", "content": "请重试"},
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "现在画面如下"},
                        {
                            "type": "image_url",
                            "image_url": {
                                "url": current_image.to_data_url(),
                                "detail": "high"
                            }
                        }
                    ]
                }
            ])
        );
    }

    #[test]
    fn image_only_prompt_omits_empty_text_block() {
        let images = [sample_image(ImageDetail::Auto)];
        let request = AgentRequest::new("system", &[], "", &[], 2).with_images(&images);

        let responses_input = responses_conversation(&request);
        assert_eq!(
            serde_json::Value::Array(responses_input),
            serde_json::json!([
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {
                            "type": "input_image",
                            "image_url": images[0].to_data_url(),
                            "detail": "auto"
                        }
                    ]
                }
            ])
        );

        let chat_payload =
            serde_json::to_value(chat_messages(&request)).expect("Chat 消息应可序列化");
        assert_eq!(
            chat_payload[1],
            serde_json::json!({
                "role": "user",
                "content": [
                    {
                        "type": "image_url",
                        "image_url": {
                            "url": images[0].to_data_url(),
                            "detail": "auto"
                        }
                    }
                ]
            })
        );
    }

    #[tokio::test]
    async fn complete_with_tools_rejects_more_than_max_images_before_http() {
        let client = AiClient::new(AiClientConfig {
            base_url: "http://127.0.0.1:1/v1".to_owned(),
            model: "vision-test".to_owned(),
            bearer_token: "test-token".to_owned(),
            protocol: AiProtocol::Auto,
        })
        .expect("客户端应构造成功");

        // 当前轮直接超过上限（6 张）。
        let six_images = vec![sample_image(ImageDetail::Auto); MAX_IMAGES_PER_REQUEST + 1];
        let mut executor = NoopExecutor;
        let err = client
            .complete_with_tools(
                AgentRequest::new("sys", &[], "看图", &[], 2).with_images(&six_images),
                &mut executor,
            )
            .await
            .expect_err("超过单次请求最大图片数必须报错");
        assert!(matches!(err, AiError::Configuration(_)));

        // 历史轮次与当前轮合计超过上限（3 + 3 = 6 张）。
        let history = [ConversationTurn::with_images(
            "历史",
            vec![sample_image(ImageDetail::Auto); 3],
            "收到",
        )];
        let current = vec![sample_image(ImageDetail::Auto); 3];
        let err = client
            .complete_with_tools(
                AgentRequest::new("sys", &history, "继续看图", &[], 2).with_images(&current),
                &mut executor,
            )
            .await
            .expect_err("历史与当前轮合计超限也必须报错");
        assert!(matches!(err, AiError::Configuration(_)));
    }

    #[tokio::test]
    async fn responses_protocol_multimodal_tool_loop_works_end_to_end() {
        let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
        let state = Arc::clone(&captured);

        let router = Router::new()
            .route(
                "/v1/responses",
                post(
                    |State(store): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                        let round = {
                            let mut guard = store.lock().expect("锁不应中毒");
                            guard.push(body);
                            guard.len()
                        };
                        if round == 1 {
                            Json(serde_json::json!({
                                "output": [{
                                    "type": "function_call",
                                    "call_id": "call-vision-1",
                                    "name": "inspect_host",
                                    "arguments": "{\"target\":\"screen\"}"
                                }]
                            }))
                        } else {
                            Json(serde_json::json!({
                                "output": [{
                                    "type": "message",
                                    "content": [{"type": "output_text", "text": "已结合截图与工具完成诊断"}]
                                }]
                            }))
                        }
                    },
                ),
            )
            .with_state(state);

        let base_url = spawn_mock_server(router).await;
        let client = AiClient::new(AiClientConfig {
            base_url,
            model: "gpt-4.1".to_owned(),
            bearer_token: "token-responses".to_owned(),
            protocol: AiProtocol::Responses,
        })
        .expect("客户端应构造成功");

        let images = [sample_image(ImageDetail::High)];
        let tools = [ToolDefinition {
            name: "inspect_host".to_owned(),
            description: "检查主机状态".to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"target": {"type": "string"}},
                "required": ["target"],
                "additionalProperties": false
            }),
        }];
        let mut executor = RecordingExecutor { calls: Vec::new() };
        let answer = client
            .complete_with_tools(
                AgentRequest::new("系统约束", &[], "分析这张截图", &tools, 4).with_images(&images),
                &mut executor,
            )
            .await
            .expect("Responses 图文工具循环应成功");

        assert_eq!(answer, "已结合截图与工具完成诊断");
        assert_eq!(executor.calls.len(), 1);
        assert_eq!(executor.calls[0].name, "inspect_host");

        let requests = captured.lock().expect("锁不应中毒");
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0]["input"][0],
            serde_json::json!({
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "分析这张截图"},
                    {
                        "type": "input_image",
                        "image_url": images[0].to_data_url(),
                        "detail": "high"
                    }
                ]
            })
        );
        assert_eq!(requests[1]["input"][0], requests[0]["input"][0]);
        assert_eq!(requests[1]["input"][2]["type"], "function_call_output");
        assert_eq!(requests[1]["input"][2]["call_id"], "call-vision-1");
        assert_eq!(
            requests[1]["input"][2]["output"],
            "tool-result:inspect_host"
        );
    }

    fn fallback_mock_router(
        captured_responses: Arc<Mutex<Vec<Value>>>,
        captured_chat: Arc<Mutex<Vec<Value>>>,
    ) -> Router {
        Router::new()
            .route(
                "/v1/responses",
                post(move |Json(body): Json<Value>| {
                    let resp_store = Arc::clone(&captured_responses);
                    async move {
                        resp_store.lock().expect("锁不应中毒").push(body);
                        (
                            StatusCode::NOT_FOUND,
                            Json(serde_json::json!({"error": "responses unsupported"})),
                        )
                    }
                }),
            )
            .route(
                "/v1/chat/completions",
                post(move |Json(body): Json<Value>| {
                    let chat_store = Arc::clone(&captured_chat);
                    async move {
                        let round = {
                            let mut guard = chat_store.lock().expect("锁不应中毒");
                            guard.push(body);
                            guard.len()
                        };
                        if round == 1 {
                            Json(serde_json::json!({
                                "choices": [{
                                    "message": {
                                        "role": "assistant",
                                        "content": null,
                                        "tool_calls": [{
                                            "id": "call-chat-1",
                                            "type": "function",
                                            "function": {
                                                "name": "ping_check",
                                                "arguments": "{\"host\":\"127.0.0.1\"}"
                                            }
                                        }]
                                    }
                                }]
                            }))
                        } else {
                            Json(serde_json::json!({
                                "choices": [{
                                    "message": {
                                        "role": "assistant",
                                        "content": "Chat Completions 回退分析完成"
                                    }
                                }]
                            }))
                        }
                    }
                }),
            )
    }

    #[tokio::test]
    async fn auto_protocol_fallback_preserves_images_and_history_in_chat_completions() {
        let captured_responses = Arc::new(Mutex::new(Vec::<Value>::new()));
        let captured_chat = Arc::new(Mutex::new(Vec::<Value>::new()));
        let router =
            fallback_mock_router(Arc::clone(&captured_responses), Arc::clone(&captured_chat));

        let base_url = spawn_mock_server(router).await;
        let client = AiClient::new(AiClientConfig {
            base_url,
            model: "gpt-4o-mini".to_owned(),
            bearer_token: "token-auto".to_owned(),
            protocol: AiProtocol::Auto,
        })
        .expect("客户端应构造成功");

        let history_image = sample_image(ImageDetail::Low);
        let current_image = ImageInput::from_bytes("image/webp", &[0x52, 0x49, 0x46, 0x46])
            .expect("测试 WebP 应合法")
            .with_detail(ImageDetail::Auto);
        let history = [ConversationTurn::with_images(
            "历史截图",
            vec![history_image.clone()],
            "收到历史截图",
        )];
        let current_images = [current_image.clone()];
        let tools = [ToolDefinition {
            name: "ping_check".to_owned(),
            description: "连通性检测".to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"host": {"type": "string"}},
                "required": ["host"]
            }),
        }];
        let mut executor = RecordingExecutor { calls: Vec::new() };

        let answer = client
            .complete_with_tools(
                AgentRequest::new("系统提示", &history, "请结合新图排查", &tools, 4)
                    .with_images(&current_images),
                &mut executor,
            )
            .await
            .expect("Auto 回退 Chat Completions 应携带图片并成功完成");

        assert_eq!(answer, "Chat Completions 回退分析完成");
        assert_eq!(executor.calls.len(), 1);
        assert_eq!(executor.calls[0].name, "ping_check");

        // 确认先尝试了 Responses API 且带图
        let resp_reqs = captured_responses.lock().expect("锁不应中毒");
        assert_eq!(resp_reqs.len(), 1);
        assert_eq!(resp_reqs[0]["input"][0]["type"], "message");
        assert_eq!(
            resp_reqs[0]["input"][0]["content"][1]["image_url"],
            history_image.to_data_url()
        );
        assert_eq!(
            resp_reqs[0]["input"][2]["content"][1]["image_url"],
            current_image.to_data_url()
        );

        // 确认回退后的 Chat Completions 请求完整携带了历史图片与当前图片
        let chat_reqs = captured_chat.lock().expect("锁不应中毒");
        assert_eq!(chat_reqs.len(), 2);
        assert_eq!(
            chat_reqs[0]["messages"][1],
            serde_json::json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "历史截图"},
                    {
                        "type": "image_url",
                        "image_url": {
                            "url": history_image.to_data_url(),
                            "detail": "low"
                        }
                    }
                ]
            })
        );
        assert_eq!(
            chat_reqs[0]["messages"][3],
            serde_json::json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "请结合新图排查"},
                    {
                        "type": "image_url",
                        "image_url": {
                            "url": current_image.to_data_url(),
                            "detail": "auto"
                        }
                    }
                ]
            })
        );
        assert_eq!(chat_reqs[1]["messages"][5]["role"], "tool");
        assert_eq!(chat_reqs[1]["messages"][5]["tool_call_id"], "call-chat-1");
        assert_eq!(
            chat_reqs[1]["messages"][5]["content"],
            "tool-result:ping_check"
        );
    }
}
