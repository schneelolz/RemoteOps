//! `RemoteOps` AI 图形 Provider 抽象与原生 Windows 桌面引擎。

use async_trait::async_trait;
use remoteops_domain::{RequestId, SessionId, VisualActionResult, VisualObservation, VisualTarget};
use thiserror::Error;

#[cfg(windows)]
pub mod windows_provider;

#[cfg(windows)]
pub mod windows_mcp_stdio;

#[cfg(windows)]
mod windows_native;

/// Provider 运行错误。
#[derive(Debug, Error)]
pub enum VisualProviderError {
    /// 当前没有可用的交互式桌面。
    #[error("没有可用的交互式桌面")]
    NoInteractiveDesktop,
    /// Provider 尚未连接或已停止。
    #[error("图形 Provider 未连接")]
    Unavailable,
    /// Provider 返回了安全拒绝。
    #[error("图形操作被拒绝：{0}")]
    Rejected(String),
    /// Provider 协议或进程错误。
    #[error("图形 Provider 错误：{0}")]
    Protocol(String),
}

/// 交互式 Windows 图形 Provider 的最小接口。
#[async_trait]
pub trait VisualProvider: Send + Sync {
    /// 获取当前桌面状态；`display_id` 为 `None` 时默认截取主屏。
    async fn observe(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        include_screenshot: bool,
        include_ui_tree: bool,
        display_id: Option<&str>,
    ) -> Result<VisualObservation, VisualProviderError>;

    /// 按已观察到的窗口指纹前置激活指定顶级窗口。
    async fn focus_window(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        window_fingerprint: &str,
    ) -> Result<VisualActionResult, VisualProviderError>;

    /// 等待 Provider 内部状态条件满足。
    async fn wait_for(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        condition: &str,
        timeout_millis: u64,
    ) -> Result<VisualObservation, VisualProviderError>;

    /// 调用 UIA 控件动作。
    async fn invoke(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        target: &VisualTarget,
        action: &str,
    ) -> Result<VisualActionResult, VisualProviderError>;

    /// 向 UIA 文本控件输入文字。
    async fn type_text(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        target: &VisualTarget,
        text: &str,
    ) -> Result<VisualActionResult, VisualProviderError>;

    /// 发送经过坐标校验的输入回退。
    async fn send_input(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        target: &VisualTarget,
        input: &str,
    ) -> Result<VisualActionResult, VisualProviderError>;

    /// 停止当前图形会话。
    async fn stop(&self, session_id: SessionId) -> Result<(), VisualProviderError>;
}

/// 默认 Provider，明确报告当前宿主没有交互式图形能力。
#[derive(Default)]
pub struct UnavailableVisualProvider;

/// Windows 用户 Session 中的真实图形 Provider。
///
/// 默认通过进程内常驻的原生 Win32 / COM UIA / WIC 专用 STA 工作线程执行观察与输入，
/// 消除每次操作冷启 PowerShell 的延迟；配置 `REMOTEOPS_WINDOWS_MCP_ENABLED=1` 时，
/// 仍保留受校验和监管的外部 Windows-MCP 通道。
#[cfg(windows)]
pub struct WindowsVisualProvider {
    native: windows_native::NativeVisualHost,
    mcp_supervisor: tokio::sync::Mutex<Option<windows_provider::WindowsMcpSupervisor>>,
    stdio_mcp: tokio::sync::Mutex<Option<windows_mcp_stdio::WindowsMcpStdioClient>>,
    stdio_config: Option<windows_provider::WindowsMcpConfig>,
    mcp_configuration_error: Option<String>,
}

#[cfg(windows)]
impl Default for WindowsVisualProvider {
    fn default() -> Self {
        let (mcp_supervisor, mut mcp_configuration_error) =
            match windows_provider::WindowsMcpSupervisor::from_environment() {
                Ok(supervisor) => (supervisor, None),
                Err(error) => {
                    tracing::error!(%error, "Windows-MCP configuration rejected");
                    (None, Some(error))
                }
            };
        let stdio_config = if std::env::var("REMOTEOPS_WINDOWS_MCP_ENABLED")
            .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            && std::env::var("REMOTEOPS_WINDOWS_MCP_PROTOCOL")
                .map_or(true, |value| !value.eq_ignore_ascii_case("remoteops-pipe"))
        {
            match (
                std::env::var_os("REMOTEOPS_WINDOWS_MCP_PATH"),
                std::env::var("REMOTEOPS_WINDOWS_MCP_SHA256"),
            ) {
                (Some(executable), Ok(sha256)) => {
                    let config = windows_provider::WindowsMcpConfig {
                        executable: executable.into(),
                        sha256,
                    };
                    config.validate().map_or_else(
                        |error| {
                            tracing::error!(%error, "Windows-MCP stdio configuration rejected");
                            None
                        },
                        |()| Some(config),
                    )
                }
                _ => None,
            }
        } else {
            None
        };
        let stdio_enabled = std::env::var("REMOTEOPS_WINDOWS_MCP_ENABLED")
            .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            && std::env::var("REMOTEOPS_WINDOWS_MCP_PROTOCOL")
                .map_or(true, |value| !value.eq_ignore_ascii_case("remoteops-pipe"));
        if stdio_enabled && stdio_config.is_none() && mcp_configuration_error.is_none() {
            mcp_configuration_error =
                Some("已启用 Windows-MCP stdio，但路径或 SHA-256 配置无效".to_owned());
        }
        Self {
            native: windows_native::NativeVisualHost::default(),
            mcp_supervisor: tokio::sync::Mutex::new(mcp_supervisor),
            stdio_mcp: tokio::sync::Mutex::new(None),
            stdio_config,
            mcp_configuration_error,
        }
    }
}

#[cfg(windows)]
impl WindowsVisualProvider {
    async fn ensure_mcp_started(&self) -> Result<(), VisualProviderError> {
        if let Some(error) = &self.mcp_configuration_error {
            return Err(VisualProviderError::Protocol(format!(
                "Windows-MCP 配置无效：{error}"
            )));
        }
        let mut supervisor = self.mcp_supervisor.lock().await;
        if let Some(supervisor) = supervisor.as_mut() {
            supervisor.start().map_err(|error| {
                VisualProviderError::Protocol(format!("Windows-MCP 启动失败：{error}"))
            })?;
        }
        drop(supervisor);
        if let Some(config) = self.stdio_config.as_ref() {
            let mut client = self.stdio_mcp.lock().await;
            if client.as_mut().is_some_and(|client| !client.is_usable())
                && let Some(mut stopped) = client.take()
            {
                stopped.stop().await;
            }
            if client.is_none() {
                let mut started = windows_mcp_stdio::WindowsMcpStdioClient::start(config)
                    .await
                    .map_err(|error| {
                        VisualProviderError::Protocol(format!(
                            "Windows-MCP stdio 启动失败：{error}"
                        ))
                    })?;
                let tools = started.list_tools().await.map_err(|error| {
                    VisualProviderError::Protocol(format!("Windows-MCP 工具发现失败：{error}"))
                })?;
                if !tools.iter().any(|tool| tool == "Snapshot")
                    || !tools.iter().any(|tool| tool == "Screenshot")
                {
                    started.stop().await;
                    return Err(VisualProviderError::Protocol(
                        "Windows-MCP 缺少 Snapshot/Screenshot 工具".into(),
                    ));
                }
                *client = Some(started);
            }
        }
        Ok(())
    }

    async fn observe_external_mcp(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        include_screenshot: bool,
        include_ui_tree: bool,
    ) -> Result<Option<VisualObservation>, VisualProviderError> {
        let mut supervisor = self.mcp_supervisor.lock().await;
        if self.stdio_config.is_some() {
            return Ok(None);
        }
        let Some(supervisor) = supervisor.as_mut() else {
            return Ok(None);
        };
        let value = supervisor
            .request(&windows_provider::ProviderCommand::Observe {
                screenshot: include_screenshot,
                ui_tree: include_ui_tree,
            })
            .await
            .map_err(|error| {
                VisualProviderError::Protocol(format!("Windows-MCP 观察失败：{error}"))
            })?;
        let mut observation: VisualObservation =
            serde_json::from_value(value).map_err(|error| {
                VisualProviderError::Protocol(format!("Windows-MCP 观察结果无效：{error}"))
            })?;
        observation.request_id = request_id;
        observation.session_id = session_id;
        Ok(Some(observation))
    }

    async fn verify_foreground_target(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        target: &VisualTarget,
        include_ui_tree: bool,
        allow_popup_window: bool,
    ) -> Result<VisualObservation, VisualProviderError> {
        let expected = match target {
            VisualTarget::Control {
                window_fingerprint, ..
            }
            | VisualTarget::Coordinate {
                window_fingerprint, ..
            } => window_fingerprint,
        };
        let observation = self
            .observe_desktop(request_id, session_id, false, include_ui_tree, None)
            .await?;
        if allow_popup_window && expected == "popup" {
            if observation.state != remoteops_domain::VisualSessionState::Ready {
                return Err(VisualProviderError::Rejected(
                    "当前没有可用的交互式桌面，拒绝图形输入".into(),
                ));
            }
            return Ok(observation);
        }
        if observation.active_window_fingerprint.as_deref() != Some(expected.as_str()) {
            return Err(VisualProviderError::Rejected(
                "目标窗口已不是当前前台窗口，拒绝图形输入".into(),
            ));
        }
        Ok(observation)
    }

    async fn focus_window_native(
        &self,
        window_fingerprint: &str,
    ) -> Result<FocusedWindowIdentity, VisualProviderError> {
        let fingerprint = window_fingerprint.trim();
        if fingerprint.is_empty() {
            return Err(VisualProviderError::Rejected(
                "window_fingerprint 不能为空".into(),
            ));
        }
        let stdout = self.native.focus_window(fingerprint).await?;
        let parsed: serde_json::Value = serde_json::from_slice(&stdout)
            .map_err(|e| VisualProviderError::Protocol(format!("窗口激活结果无效：{e}")))?;
        let window_id = parsed
            .get("window_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| VisualProviderError::Protocol("窗口激活结果缺少 window_id".into()))?
            .to_owned();
        let process_id = parsed
            .get("process_id")
            .and_then(serde_json::Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| VisualProviderError::Protocol("窗口激活结果缺少 process_id".into()))?;
        let session_id = parsed
            .get("session_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| VisualProviderError::Protocol("窗口激活结果缺少 session_id".into()))?
            .to_owned();
        Ok(FocusedWindowIdentity {
            window_handle: window_id,
            pid: process_id,
            windows_session: session_id,
        })
    }

    async fn invoke_uia(
        &self,
        target: &VisualTarget,
        action: &str,
    ) -> Result<String, VisualProviderError> {
        let VisualTarget::Control {
            window_fingerprint,
            automation_id,
            name,
            control_type,
            target_fingerprint,
            ..
        } = target
        else {
            return Err(VisualProviderError::Rejected(
                "坐标目标必须经过单独审批，当前拒绝回退输入".into(),
            ));
        };
        if !is_supported_uia_action(action) {
            return Err(VisualProviderError::Rejected(format!(
                "不支持的 UIA 动作：{action}"
            )));
        }
        self.native
            .invoke(
                window_fingerprint,
                automation_id.as_deref().unwrap_or_default(),
                name.as_deref().unwrap_or_default(),
                control_type.as_deref().unwrap_or_default(),
                target_fingerprint,
                action,
            )
            .await
    }

    async fn type_text_uia(
        &self,
        target: &VisualTarget,
        text: &str,
    ) -> Result<TextInputMethod, VisualProviderError> {
        let VisualTarget::Control {
            window_fingerprint,
            automation_id,
            name,
            target_fingerprint,
            control_type,
            ..
        } = target
        else {
            return Err(VisualProviderError::Rejected(
                "文本输入必须定位到 UIA 控件，拒绝坐标回退".into(),
            ));
        };
        if automation_id.is_none() && name.is_none() {
            return Err(VisualProviderError::Rejected(
                "UIA 文本目标缺少 automation_id 或 name".into(),
            ));
        }
        let method = self
            .native
            .type_text(
                window_fingerprint,
                automation_id.as_deref().unwrap_or_default(),
                name.as_deref().unwrap_or_default(),
                control_type.as_deref().unwrap_or_default(),
                target_fingerprint,
                text,
            )
            .await?;
        Ok(if method == "unicode_send_input" {
            TextInputMethod::UnicodeSendInput
        } else {
            TextInputMethod::ValuePattern
        })
    }

    async fn send_coordinate_input(
        &self,
        target: &VisualTarget,
        input: &str,
        observation: &VisualObservation,
    ) -> Result<(), VisualProviderError> {
        let VisualTarget::Coordinate {
            x,
            y,
            window_fingerprint,
            screenshot_scale_percent,
            end_x,
            end_y,
            display_id,
            ..
        } = target
        else {
            return Err(VisualProviderError::Rejected(
                "非坐标目标禁止使用鼠标键盘回退".into(),
            ));
        };
        if *screenshot_scale_percent == 0 {
            return Err(VisualProviderError::Rejected("截图缩放比例无效".into()));
        }
        let is_drag = matches!(input, "drag" | "drag_left");
        let endpoint = match (end_x, end_y) {
            (Some(end_x), Some(end_y)) => Some((*end_x, *end_y)),
            (None, None) => None,
            _ => {
                return Err(VisualProviderError::Rejected(
                    "拖拽终点必须同时提供 end_x 和 end_y".into(),
                ));
            }
        };
        if is_drag != endpoint.is_some() {
            return Err(VisualProviderError::Rejected(
                if is_drag {
                    "拖拽输入缺少终点"
                } else {
                    "只有拖拽输入允许提供终点"
                }
                .into(),
            ));
        }
        if !is_supported_input(input) {
            return Err(VisualProviderError::Rejected("不支持的图形输入".into()));
        }
        let display = observation
            .displays
            .iter()
            .find(|display| &display.display_id == display_id)
            .ok_or_else(|| VisualProviderError::Rejected("目标显示器不存在".into()))?;
        let start = map_screenshot_point(*x, *y, display, *screenshot_scale_percent)?;
        let end = endpoint
            .map(|(ex, ey)| map_screenshot_point(ex, ey, display, *screenshot_scale_percent))
            .transpose()?;
        self.native
            .send_input(window_fingerprint, input, start.0, start.1, end)
            .await
    }

    #[allow(clippy::too_many_lines)]
    async fn observe_desktop(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        include_screenshot: bool,
        include_ui_tree: bool,
        display_id: Option<&str>,
    ) -> Result<VisualObservation, VisualProviderError> {
        self.ensure_mcp_started().await?;
        let requested_display = display_id.map(str::trim).filter(|value| !value.is_empty());
        // 上游文本仅用于状态证据；安全窗口指纹仍由下方原生句柄采集产生。
        let upstream_snapshot = if self.stdio_config.is_some() {
            let mut client = self.stdio_mcp.lock().await;
            Some(
                client
                    .as_mut()
                    .ok_or_else(|| {
                        VisualProviderError::Protocol("Windows-MCP stdio 尚未初始化".into())
                    })?
                    .snapshot(include_ui_tree)
                    .await
                    .map_err(|error| {
                        VisualProviderError::Protocol(format!("Windows-MCP 观察失败：{error}"))
                    })?,
            )
        } else {
            None
        };
        if requested_display.is_none()
            && let Some(observation) = self
                .observe_external_mcp(request_id, session_id, include_screenshot, include_ui_tree)
                .await?
        {
            return Ok(observation);
        }

        let native_output = self
            .native
            .observe(include_screenshot, include_ui_tree, requested_display)
            .await?;
        let value: serde_json::Value = serde_json::from_slice(&native_output.json)
            .map_err(|e| VisualProviderError::Protocol(format!("桌面采集结果无效：{e}")))?;
        let displays: Vec<remoteops_domain::VisualDisplay> = serde_json::from_value(
            value.get("displays").cloned().unwrap_or_default(),
        )
        .map_err(|error| VisualProviderError::Protocol(format!("显示器采集结构无效：{error}")))?;
        let windows = serde_json::from_value(value.get("windows").cloned().unwrap_or_default())
            .map_err(|error| VisualProviderError::Protocol(format!("窗口采集结构无效：{error}")))?;
        let active_window_fingerprint = value
            .get("active_window_fingerprint")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let screenshot_base64 = (!native_output.png.is_empty()).then(|| {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.encode(&native_output.png)
        });
        let screenshot_width = value
            .get("screenshot_width")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let screenshot_height = value
            .get("screenshot_height")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let screenshot_scale_percent = value
            .get("screenshot_scale_percent")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let cursor_x = value
            .get("cursor")
            .and_then(|v| v.get("x"))
            .and_then(serde_json::Value::as_i64)
            .and_then(|v| i32::try_from(v).ok());
        let cursor_y = value
            .get("cursor")
            .and_then(|v| v.get("y"))
            .and_then(serde_json::Value::as_i64)
            .and_then(|v| i32::try_from(v).ok());
        let state = value
            .get("state")
            .cloned()
            .and_then(|state| serde_json::from_value(state).ok())
            .unwrap_or(remoteops_domain::VisualSessionState::NoInteractiveDesktop);
        if state == remoteops_domain::VisualSessionState::Ready
            && let Some(requested) = requested_display
            && !displays
                .iter()
                .any(|display| display.display_id == requested)
        {
            return Err(VisualProviderError::Rejected(format!(
                "目标显示器不存在：{requested}"
            )));
        }
        let mut ui_tree = value.get("ui_tree").cloned().filter(|v| !v.is_null());
        if let Some(tree) = ui_tree.as_mut().and_then(serde_json::Value::as_object_mut)
            && let Some(snapshot) = upstream_snapshot
        {
            tree.insert(
                "upstream".into(),
                serde_json::json!({
                    "provider": "windows-mcp-stdio",
                    "initialized": true,
                    "snapshot": snapshot
                }),
            );
        }
        Ok(VisualObservation {
            request_id,
            session_id,
            provider_instance_id: "windows-native-desktop".into(),
            state,
            windows,
            displays,
            active_window_fingerprint,
            ui_tree,
            screenshot_base64,
            screenshot_width,
            screenshot_height,
            screenshot_scale_percent,
            cursor_x,
            cursor_y,
            redacted: false,
        })
    }
}

#[cfg(windows)]
struct FocusedWindowIdentity {
    window_handle: String,
    pid: u32,
    windows_session: String,
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TextInputMethod {
    ValuePattern,
    UnicodeSendInput,
}

#[cfg(windows)]
#[async_trait]
impl VisualProvider for WindowsVisualProvider {
    async fn observe(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        include_screenshot: bool,
        include_ui_tree: bool,
        display_id: Option<&str>,
    ) -> Result<VisualObservation, VisualProviderError> {
        self.observe_desktop(
            request_id,
            session_id,
            include_screenshot,
            include_ui_tree,
            display_id,
        )
        .await
    }

    async fn focus_window(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        window_fingerprint: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        let focused = self.focus_window_native(window_fingerprint).await?;
        let observation = self
            .observe_desktop(request_id, session_id, false, false, None)
            .await?;
        let effect_verified = focus_window_verified(
            &observation,
            &focused.window_handle,
            focused.pid,
            &focused.windows_session,
            window_fingerprint,
        );
        Ok(VisualActionResult {
            request_id,
            session_id,
            action_sent: true,
            effect_verified,
            observation: Some(observation),
            error_code: (!effect_verified).then(|| "window_focus_not_verified".to_owned()),
            message: if effect_verified {
                "目标窗口已前置激活并验证为当前前台窗口".into()
            } else {
                "已发送窗口前置激活请求，但后置观察未确认前台窗口已切换至目标窗口".into()
            },
        })
    }

    async fn wait_for(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        condition: &str,
        timeout_millis: u64,
    ) -> Result<VisualObservation, VisualProviderError> {
        let condition = remoteops_domain::VisualWaitCondition::parse(condition)
            .map_err(VisualProviderError::Rejected)?;
        let timeout_millis = remoteops_domain::normalize_visual_wait_timeout(Some(timeout_millis))
            .map_err(VisualProviderError::Rejected)?;
        let include_screenshot = matches!(
            condition,
            remoteops_domain::VisualWaitCondition::Hash { .. }
        );
        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_millis);
        loop {
            let observation = self
                .observe_desktop(request_id, session_id, include_screenshot, true, None)
                .await?;
            if condition.matches(&observation) {
                return Ok(observation);
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(VisualProviderError::Rejected(
                    "图形等待超时：条件未满足".to_owned(),
                ));
            }
            tokio::time::sleep_until(std::cmp::min(
                deadline,
                now + std::time::Duration::from_millis(200),
            ))
            .await;
        }
    }

    async fn invoke(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        target: &VisualTarget,
        action: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        let before = self
            .verify_foreground_target(request_id, session_id, target, true, true)
            .await?;
        let used_pattern = self.invoke_uia(target, action).await?;
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        let mut observation = self
            .observe_desktop(request_id, session_id, false, true, None)
            .await?;
        let effect_verified = observed_uia_change(&before, &observation)
            || foreground_window_switched(&before, &observation);
        compact_action_observation_ui_tree(&mut observation);
        Ok(VisualActionResult {
            request_id,
            session_id,
            action_sent: true,
            effect_verified,
            observation: Some(observation),
            error_code: None,
            message: format!(
                "UIA 控件动作（{action}，经 {used_pattern}）已发送；效果状态依据 UIA 变化或前台切换判定"
            ),
        })
    }

    async fn type_text(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        target: &VisualTarget,
        text: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        let before = self
            .verify_foreground_target(request_id, session_id, target, true, false)
            .await?;
        let method = self.type_text_uia(target, text).await?;
        let needs_post_uia = method != TextInputMethod::ValuePattern;
        if needs_post_uia {
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        }
        let mut observation = self
            .observe_desktop(request_id, session_id, false, needs_post_uia, None)
            .await?;
        let (effect_verified, message) = match method {
            TextInputMethod::ValuePattern => (
                true,
                "已通过 UIA ValuePattern 完成文本输入并完成后置观察".to_owned(),
            ),
            TextInputMethod::UnicodeSendInput => (
                text.is_empty() || observed_uia_change(&before, &observation),
                "控件不支持 ValuePattern，已通过 Win32 Unicode SendInput 兜底发送文本并完成后置观察"
                    .to_owned(),
            ),
        };
        compact_action_observation_ui_tree(&mut observation);
        Ok(VisualActionResult {
            request_id,
            session_id,
            action_sent: true,
            effect_verified,
            observation: Some(observation),
            error_code: None,
            message,
        })
    }

    async fn send_input(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        target: &VisualTarget,
        input: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        let (action, embedded_endpoint) = parse_visual_input(input)?;
        let effective_target = target_with_drag_endpoint(target, embedded_endpoint)?;
        // 鼠标移动和拖拽按光标坐标验收，前置检查无需遍历 UIA 树。
        let needs_pre_uia = !matches!(action, "move" | "drag" | "drag_left");
        let before = self
            .verify_foreground_target(
                request_id,
                session_id,
                &effective_target,
                needs_pre_uia,
                false,
            )
            .await?;
        let VisualTarget::Coordinate { display_id, .. } = &effective_target else {
            return Err(VisualProviderError::Rejected(
                "回退输入必须是坐标目标".into(),
            ));
        };
        let Some(display) = before
            .displays
            .iter()
            .find(|display| &display.display_id == display_id)
        else {
            return Err(VisualProviderError::Rejected("目标显示器不存在".into()));
        };
        if !effective_target.is_valid_for_display(display) {
            return Err(VisualProviderError::Rejected(
                "坐标目标或拖拽终点超出目标显示器边界".into(),
            ));
        }
        self.send_coordinate_input(&effective_target, action, &before)
            .await?;
        if needs_pre_uia {
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        }
        let mut observation = self
            .observe_desktop(request_id, session_id, false, needs_pre_uia, None)
            .await?;
        let effect_verified = if needs_pre_uia {
            observed_uia_change(&before, &observation)
                || foreground_window_switched(&before, &observation)
        } else {
            cursor_effect_verified(&effective_target, action, display, &observation)
        };
        compact_action_observation_ui_tree(&mut observation);
        let is_text = action.starts_with("text:");
        Ok(VisualActionResult {
            request_id,
            session_id,
            action_sent: true,
            effect_verified,
            observation: Some(observation),
            error_code: (!effect_verified).then(|| "effect_not_observable".to_owned()),
            message: if effect_verified {
                if is_text {
                    "受控 Unicode 文本输入已发送并完成 UIA 后置观察".into()
                } else {
                    "坐标或快捷键输入已发送并完成 UIA 后置观察".into()
                }
            } else if is_text {
                "受控 Unicode 文本输入已发送；当前 Provider 未取得可证明的界面变化".into()
            } else {
                "坐标或快捷键输入已发送；当前 Provider 未取得可证明的界面变化".into()
            },
        })
    }

    async fn stop(&self, _session_id: SessionId) -> Result<(), VisualProviderError> {
        self.native.stop();
        if let Some(mut client) = self.stdio_mcp.lock().await.take() {
            client.stop().await;
        }
        if let Some(supervisor) = self.mcp_supervisor.lock().await.as_mut() {
            supervisor.stop().await;
        }
        Ok(())
    }
}

// 以下解析与校验函数只服务 Windows 的坐标回退路径；
// 缺少 cfg 时 Linux 构建会把它们当成 dead code 并在 -D warnings 下编译失败。
#[cfg(windows)]
type VisualInputParts<'a> = (&'a str, Option<(i32, i32)>);

#[cfg(windows)]
fn parse_visual_input(input: &str) -> Result<VisualInputParts<'_>, VisualProviderError> {
    if let Some(value) = input.strip_prefix("drag_to:") {
        let (x, y) = value
            .split_once(',')
            .ok_or_else(|| VisualProviderError::Rejected("拖拽终点格式无效".into()))?;
        let x = x
            .parse::<i32>()
            .map_err(|_| VisualProviderError::Rejected("拖拽终点 X 无效".into()))?;
        let y = y
            .parse::<i32>()
            .map_err(|_| VisualProviderError::Rejected("拖拽终点 Y 无效".into()))?;
        return Ok(("drag", Some((x, y))));
    }
    Ok((input, None))
}

#[cfg(windows)]
fn target_with_drag_endpoint(
    target: &VisualTarget,
    endpoint: Option<(i32, i32)>,
) -> Result<VisualTarget, VisualProviderError> {
    let Some((end_x, end_y)) = endpoint else {
        return Ok(target.clone());
    };
    let VisualTarget::Coordinate {
        window_fingerprint,
        display_id,
        x,
        y,
        screenshot_scale_percent,
        end_x: current_end_x,
        end_y: current_end_y,
    } = target
    else {
        return Err(VisualProviderError::Rejected(
            "拖拽终点只能用于坐标目标".into(),
        ));
    };
    match (*current_end_x, *current_end_y) {
        (None, None) => {}
        // 兼容旧版 MCP 同时填充 drag_to:x,y 与 target.end_x/end_y 的幂等请求；坐标冲突仍严格拒绝。
        (Some(cx), Some(cy)) if cx == end_x && cy == end_y => {}
        (Some(_), Some(_)) => {
            return Err(VisualProviderError::Rejected(
                "拖拽终点重复提供且坐标不一致".into(),
            ));
        }
        _ => {
            return Err(VisualProviderError::Rejected(
                "拖拽终点必须同时提供 end_x 和 end_y".into(),
            ));
        }
    }
    Ok(VisualTarget::Coordinate {
        window_fingerprint: window_fingerprint.clone(),
        display_id: display_id.clone(),
        x: *x,
        y: *y,
        screenshot_scale_percent: *screenshot_scale_percent,
        end_x: Some(end_x),
        end_y: Some(end_y),
    })
}

#[cfg(windows)]
fn is_supported_uia_action(action: &str) -> bool {
    matches!(
        action,
        "invoke"
            | "click"
            | "submit"
            | "press_enter"
            | "toggle"
            | "select"
            | "expand"
            | "collapse"
            | "scroll_up"
            | "scroll_down"
    )
}

#[cfg(windows)]
fn is_supported_key(key: &str) -> bool {
    if key.is_empty() {
        return false;
    }
    if key.len() == 1 && key.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return true;
    }
    let upper = key.to_ascii_uppercase();
    if let Some(num) = upper.strip_prefix('F')
        && let Ok(index) = num.parse::<u8>()
        && (1..=12).contains(&index)
    {
        return true;
    }
    matches!(
        upper.as_str(),
        "ENTER"
            | "TAB"
            | "SHIFT+TAB"
            | "ESC"
            | "ESCAPE"
            | "BACKSPACE"
            | "DELETE"
            | "UP"
            | "DOWN"
            | "LEFT"
            | "RIGHT"
            | "HOME"
            | "END"
            | "SPACE"
            | "PGUP"
            | "PAGEUP"
            | "PGDN"
            | "PAGEDOWN"
            | "INSERT"
            | "INS"
            | "WIN"
            | "LWIN"
            | "WIN+R"
            | "WIN+E"
            | "WIN+D"
            | "WIN+I"
            | "WIN+X"
            | "WIN+M"
            | "CTRL+ESC"
            | "ALT+SPACE"
            | "CTRL+L"
            | "CTRL+C"
            | "CTRL+V"
            | "CTRL+X"
            | "CTRL+A"
            | "CTRL+Z"
            | "CTRL+Y"
            | "CTRL+W"
            | "CTRL+TAB"
            | "CTRL+S"
            | "CTRL+F"
            | "CTRL+N"
            | "CTRL+T"
            | "CTRL+P"
            | "CTRL+R"
            | "CTRL+H"
            | "CTRL+O"
            | "CTRL+K"
            | "CTRL+D"
            | "CTRL+B"
            | "CTRL+ENTER"
            | "SHIFT+ENTER"
            | "CTRL+SHIFT+S"
            | "CTRL+SHIFT+Z"
            | "CTRL+SHIFT+T"
            | "CTRL+SHIFT+N"
            | "CTRL+SHIFT+P"
            | "CTRL+SHIFT+F"
            | "CTRL+SHIFT+TAB"
            | "ALT+F4"
            | "ALT+TAB"
            | "ALT+LEFT"
            | "ALT+RIGHT"
            | "ALT+UP"
            | "ALT+ENTER"
            | "ALT+D"
    )
}

#[cfg(windows)]
fn is_supported_text_input(text: &str) -> bool {
    !text.is_empty() && text.chars().count() <= 4_096 && !text.chars().any(char::is_control)
}

#[cfg(windows)]
fn is_supported_input(input: &str) -> bool {
    matches!(
        input,
        "move"
            | "click"
            | "left_click"
            | "double_click"
            | "right_click"
            | "middle_click"
            | "wheel_up"
            | "wheel_down"
            | "drag"
            | "drag_left"
    ) || input.strip_prefix("key:").is_some_and(is_supported_key)
        || input
            .strip_prefix("text:")
            .is_some_and(is_supported_text_input)
}

/// 校验窗口前置激活后当前前台窗口是否为预期窗口（句柄/进程一致，兼容最小化还原后指纹变化）。
#[cfg(windows)]
fn focus_window_verified(
    observation: &VisualObservation,
    target_window_id: &str,
    target_pid: u32,
    target_session_id: &str,
    requested_fingerprint: &str,
) -> bool {
    if observation.state != remoteops_domain::VisualSessionState::Ready {
        return false;
    }
    let Some(active_fp) = observation.active_window_fingerprint.as_deref() else {
        return false;
    };
    if active_fp == requested_fingerprint {
        return true;
    }
    observation.windows.iter().any(|window| {
        window.fingerprint == active_fp
            && window.window_id.eq_ignore_ascii_case(target_window_id)
            && window.process_id == target_pid
            && window.session_id == target_session_id
    })
}

#[cfg(windows)]
fn map_screenshot_point(
    x: i32,
    y: i32,
    display: &remoteops_domain::VisualDisplay,
    screenshot_scale_percent: u32,
) -> Result<(i32, i32), VisualProviderError> {
    if screenshot_scale_percent == 0 || display.logical_width == 0 || display.logical_height == 0 {
        return Err(VisualProviderError::Rejected("显示器缩放信息无效".into()));
    }
    let logical_x = i64::from(display.origin_x)
        + ((i64::from(x) - i64::from(display.origin_x)) * 100
            + i64::from(screenshot_scale_percent) / 2)
            / i64::from(screenshot_scale_percent);
    let logical_y = i64::from(display.origin_y)
        + ((i64::from(y) - i64::from(display.origin_y)) * 100
            + i64::from(screenshot_scale_percent) / 2)
            / i64::from(screenshot_scale_percent);
    let logical_x = i32::try_from(logical_x)
        .map_err(|_| VisualProviderError::Rejected("X 坐标超出整数范围".into()))?;
    let logical_y = i32::try_from(logical_y)
        .map_err(|_| VisualProviderError::Rejected("Y 坐标超出整数范围".into()))?;
    if !display.contains_logical_point(logical_x, logical_y) {
        return Err(VisualProviderError::Rejected(
            "坐标超出目标显示器边界".into(),
        ));
    }
    let physical_x = i64::from(display.physical_origin_x)
        + (i64::from(logical_x - display.origin_x) * i64::from(display.physical_width)
            + i64::from(display.logical_width) / 2)
            / i64::from(display.logical_width);
    let physical_y = i64::from(display.physical_origin_y)
        + (i64::from(logical_y - display.origin_y) * i64::from(display.physical_height)
            + i64::from(display.logical_height) / 2)
            / i64::from(display.logical_height);
    Ok((
        i32::try_from(physical_x)
            .map_err(|_| VisualProviderError::Rejected("物理 X 坐标超出整数范围".into()))?,
        i32::try_from(physical_y)
            .map_err(|_| VisualProviderError::Rejected("物理 Y 坐标超出整数范围".into()))?,
    ))
}

#[cfg(windows)]
fn cursor_effect_verified(
    target: &VisualTarget,
    input: &str,
    display: &remoteops_domain::VisualDisplay,
    observation: &VisualObservation,
) -> bool {
    let Some(((start_x, start_y), end)) = target.coordinate_points() else {
        return false;
    };
    let point = if matches!(input, "drag" | "drag_left") {
        end.unwrap_or((start_x, start_y))
    } else {
        (start_x, start_y)
    };
    let Ok((expected_x, expected_y)) = map_screenshot_point(
        point.0,
        point.1,
        display,
        match target {
            VisualTarget::Coordinate {
                screenshot_scale_percent,
                ..
            } => *screenshot_scale_percent,
            VisualTarget::Control { .. } => return false,
        },
    ) else {
        return false;
    };
    let (Some(actual_x), Some(actual_y)) = (observation.cursor_x, observation.cursor_y) else {
        return false;
    };
    (actual_x - expected_x).abs() <= 2 && (actual_y - expected_y).abs() <= 2
}

/// 仅将同一前台窗口中可见的 UIA 变化作为动作效果证据。
#[cfg(windows)]
fn observed_uia_change(before: &VisualObservation, after: &VisualObservation) -> bool {
    after.state == remoteops_domain::VisualSessionState::Ready
        && before.active_window_fingerprint.is_some()
        && same_observed_window(before, after)
        && before
            .ui_tree
            .as_ref()
            .is_some_and(|tree| tree.get("available") == Some(&serde_json::Value::Bool(true)))
        && after
            .ui_tree
            .as_ref()
            .is_some_and(|tree| tree.get("available") == Some(&serde_json::Value::Bool(true)))
        && before.ui_tree.as_ref().map(native_uia_state)
            != after.ui_tree.as_ref().map(native_uia_state)
}

/// 标题或位置变化会刷新窗口指纹，使用两次观察中的原生句柄和进程核对同一窗口。
#[cfg(windows)]
fn same_observed_window(before: &VisualObservation, after: &VisualObservation) -> bool {
    if before.active_window_fingerprint == after.active_window_fingerprint {
        return before.active_window_fingerprint.is_some();
    }
    let find = |observation: &VisualObservation| {
        observation
            .windows
            .iter()
            .find(|window| {
                Some(window.fingerprint.as_str())
                    == observation.active_window_fingerprint.as_deref()
            })
            .map(|window| {
                (
                    window.window_id.clone(),
                    window.process_id,
                    window.session_id.clone(),
                )
            })
    };
    let previous = find(before);
    previous.is_some() && previous == find(after)
}

/// 点击等动作可能通过切换前台窗口产生效果（例如任务栏按钮），此时窗口内 UIA 树不再可比。
#[cfg(windows)]
fn foreground_window_switched(before: &VisualObservation, after: &VisualObservation) -> bool {
    after.state == remoteops_domain::VisualSessionState::Ready
        && before.active_window_fingerprint.is_some()
        && after.active_window_fingerprint.is_some()
        && before.active_window_fingerprint != after.active_window_fingerprint
}

/// 动作回执已完成 `effect_verified` 判定后，将回执中的 `ui_tree` 压缩为轻量摘要（约 1~4 KB），
/// 避免每次键鼠/控件动作返回数十 KB 整树触发 AI 宿主落盘截断、额外 `read_file` 回合和上下文膨胀。
/// 若当前打开了右键菜单/非任务栏弹出层且体积受控（≤ 4 KiB），仍随回执一并带上，方便直接点击菜单项。
#[cfg(windows)]
fn compact_action_observation_ui_tree(observation: &mut VisualObservation) {
    const MAX_INLINE_POPUPS_BYTES: usize = 4_096;
    let Some(tree) = observation.ui_tree.take() else {
        return;
    };
    let Some(obj) = tree.as_object() else {
        return;
    };
    let available = obj
        .get("available")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let mut summary = serde_json::Map::new();
    summary.insert("available".to_owned(), serde_json::Value::Bool(available));
    if let Some(provider) = obj.get("provider").filter(|v| !v.is_null()) {
        summary.insert("provider".to_owned(), provider.clone());
    }
    if let Some(reason) = obj.get("reason").filter(|v| !v.is_null()) {
        summary.insert("reason".to_owned(), reason.clone());
    }
    if let Some(name) = obj
        .get("name")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
    {
        summary.insert(
            "name".to_owned(),
            serde_json::Value::String(name.to_owned()),
        );
    }
    if available {
        summary.insert(
            "omitted_for_brevity".to_owned(),
            serde_json::Value::Bool(true),
        );
    }
    if let Some(popups) = obj.get("popups").and_then(serde_json::Value::as_array) {
        summary.insert(
            "popup_count".to_owned(),
            serde_json::Value::from(popups.len()),
        );
        let transient_popups: Vec<serde_json::Value> = popups
            .iter()
            .filter(|popup| !is_persistent_taskbar_popup(popup))
            .cloned()
            .collect();
        if !transient_popups.is_empty()
            && serde_json::to_string(&transient_popups)
                .is_ok_and(|encoded| encoded.len() <= MAX_INLINE_POPUPS_BYTES)
        {
            summary.insert(
                "popups".to_owned(),
                serde_json::Value::Array(transient_popups),
            );
        }
    }
    observation.ui_tree = Some(serde_json::Value::Object(summary));
}

#[cfg(windows)]
fn is_persistent_taskbar_popup(popup: &serde_json::Value) -> bool {
    let name = popup
        .get("name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let auto_id = popup
        .get("automation_id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    matches!(
        name,
        "任务栏" | "Taskbar" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    ) || auto_id.eq_ignore_ascii_case("TaskbarFrame")
}

/// 剔除上游光标、其他窗口和诊断元信息；它们不能证明目标控件操作生效。
/// 弹出层参与比较，右键菜单出现或消失都算可观测变化。
#[cfg(windows)]
fn native_uia_state(node: &serde_json::Value) -> serde_json::Value {
    fn map_nodes(value: Option<&serde_json::Value>) -> Option<Vec<serde_json::Value>> {
        value
            .and_then(serde_json::Value::as_array)
            .map(|items| items.iter().map(native_uia_state).collect())
    }
    serde_json::json!({
        "name": node.get("name"),
        "automation_id": node.get("automation_id"),
        "control_type": node.get("control_type"),
        "children": map_nodes(node.get("children")),
        "popups": map_nodes(node.get("popups"))
    })
}

/// 创建当前宿主的默认图形 Provider。
#[must_use]
pub fn default_visual_provider() -> std::sync::Arc<dyn VisualProvider> {
    #[cfg(windows)]
    {
        std::sync::Arc::new(WindowsVisualProvider::default())
    }
    #[cfg(not(windows))]
    {
        std::sync::Arc::new(UnavailableVisualProvider)
    }
}

#[async_trait]
impl VisualProvider for UnavailableVisualProvider {
    async fn observe(
        &self,
        _request_id: RequestId,
        _session_id: SessionId,
        _include_screenshot: bool,
        _include_ui_tree: bool,
        _display_id: Option<&str>,
    ) -> Result<VisualObservation, VisualProviderError> {
        Err(VisualProviderError::Unavailable)
    }
    async fn focus_window(
        &self,
        _request_id: RequestId,
        _session_id: SessionId,
        _window_fingerprint: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        Err(VisualProviderError::Unavailable)
    }
    async fn wait_for(
        &self,
        _request_id: RequestId,
        _session_id: SessionId,
        _condition: &str,
        _timeout_millis: u64,
    ) -> Result<VisualObservation, VisualProviderError> {
        Err(VisualProviderError::Unavailable)
    }
    async fn invoke(
        &self,
        _request_id: RequestId,
        _session_id: SessionId,
        _target: &VisualTarget,
        _action: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        Err(VisualProviderError::Unavailable)
    }
    async fn type_text(
        &self,
        _request_id: RequestId,
        _session_id: SessionId,
        _target: &VisualTarget,
        _text: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        Err(VisualProviderError::Unavailable)
    }
    async fn send_input(
        &self,
        _request_id: RequestId,
        _session_id: SessionId,
        _target: &VisualTarget,
        _input: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        Err(VisualProviderError::Unavailable)
    }
    async fn stop(&self, _session_id: SessionId) -> Result<(), VisualProviderError> {
        Err(VisualProviderError::Unavailable)
    }
}

/// 跨平台测试使用的内存 Provider。
#[derive(Default)]
pub struct MockVisualProvider;

#[async_trait]
impl VisualProvider for MockVisualProvider {
    async fn observe(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        include_screenshot: bool,
        include_ui_tree: bool,
        _display_id: Option<&str>,
    ) -> Result<VisualObservation, VisualProviderError> {
        Ok(VisualObservation {
            request_id,
            session_id,
            provider_instance_id: "mock".to_owned(),
            state: remoteops_domain::VisualSessionState::Ready,
            windows: Vec::new(),
            displays: Vec::new(),
            active_window_fingerprint: None,
            ui_tree: include_ui_tree.then(|| serde_json::json!({"mock": true})),
            screenshot_base64: include_screenshot.then(|| "mock".to_owned()),
            screenshot_width: include_screenshot.then_some(1),
            screenshot_height: include_screenshot.then_some(1),
            screenshot_scale_percent: include_screenshot.then_some(100),
            cursor_x: None,
            cursor_y: None,
            redacted: true,
        })
    }

    async fn focus_window(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        _window_fingerprint: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        Ok(VisualActionResult {
            request_id,
            session_id,
            action_sent: true,
            effect_verified: true,
            observation: Some(
                self.observe(request_id, session_id, false, true, None)
                    .await?,
            ),
            error_code: None,
            message: "mock focus_window completed".to_owned(),
        })
    }

    async fn wait_for(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        _condition: &str,
        _timeout_millis: u64,
    ) -> Result<VisualObservation, VisualProviderError> {
        self.observe(request_id, session_id, false, true, None)
            .await
    }

    async fn invoke(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        _target: &VisualTarget,
        _action: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        Ok(VisualActionResult {
            request_id,
            session_id,
            action_sent: true,
            effect_verified: true,
            observation: Some(
                self.observe(request_id, session_id, false, true, None)
                    .await?,
            ),
            error_code: None,
            message: "mock invoke completed".to_owned(),
        })
    }

    async fn type_text(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        target: &VisualTarget,
        _text: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        self.invoke(request_id, session_id, target, "type_text")
            .await
    }

    async fn send_input(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        target: &VisualTarget,
        _input: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        self.invoke(request_id, session_id, target, "send_input")
            .await
    }

    async fn stop(&self, _session_id: SessionId) -> Result<(), VisualProviderError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn crossdesk_sha256_parser_rejects_empty_whitespace_and_malformed_values() {
        assert_eq!(windows_native::parse_crossdesk_sha256(None), None);
        assert_eq!(windows_native::parse_crossdesk_sha256(Some("")), None);
        assert_eq!(
            windows_native::parse_crossdesk_sha256(Some("   \t\r\n")),
            None
        );
        assert_eq!(windows_native::parse_crossdesk_sha256(Some("abcd")), None);
        assert_eq!(
            windows_native::parse_crossdesk_sha256(Some(
                "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"
            )),
            None
        );
        let valid = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert_eq!(
            windows_native::parse_crossdesk_sha256(Some(valid)),
            Some(valid)
        );
    }

    #[cfg(windows)]
    #[test]
    fn drag_endpoint_merges_idempotently_and_rejects_conflicts() {
        let base = VisualTarget::Coordinate {
            window_fingerprint: "win".to_owned(),
            display_id: r"\\.\DISPLAY1".to_owned(),
            x: 100,
            y: 200,
            screenshot_scale_percent: 100,
            end_x: Some(1060),
            end_y: Some(361),
        };
        let merged = target_with_drag_endpoint(&base, Some((1060, 361)))
            .expect("相同坐标应幂等合并兼容旧版 MCP");
        assert_eq!(merged, base);

        let conflict =
            target_with_drag_endpoint(&base, Some((999, 361))).expect_err("冲突拖拽终点必须拒绝");
        assert!(conflict.to_string().contains("不一致"));

        let half = VisualTarget::Coordinate {
            window_fingerprint: "win".to_owned(),
            display_id: r"\\.\DISPLAY1".to_owned(),
            x: 100,
            y: 200,
            screenshot_scale_percent: 100,
            end_x: Some(1060),
            end_y: None,
        };
        assert!(target_with_drag_endpoint(&half, Some((1060, 361))).is_err());

        let clean = VisualTarget::Coordinate {
            window_fingerprint: "win".to_owned(),
            display_id: r"\\.\DISPLAY1".to_owned(),
            x: 100,
            y: 200,
            screenshot_scale_percent: 100,
            end_x: None,
            end_y: None,
        };
        let filled =
            target_with_drag_endpoint(&clean, Some((1060, 361))).expect("单处提供终点应正常填充");
        assert_eq!(filled, base);
    }

    #[cfg(windows)]
    #[test]
    fn keyboard_input_supports_system_shortcuts_and_validates_bounds() {
        for valid in [
            "key:ENTER",
            "key:CTRL+A",
            "key:PGUP",
            "key:PAGEUP",
            "key:PGDN",
            "key:PAGEDOWN",
            "key:INSERT",
            "key:WIN",
            "key:LWIN",
            "key:WIN+R",
            "key:WIN+E",
            "key:WIN+D",
            "key:WIN+I",
            "key:WIN+X",
            "key:WIN+M",
            "key:CTRL+ESC",
            "key:ALT+SPACE",
            "key:CTRL+S",
            "key:CTRL+F",
            "key:CTRL+N",
            "key:CTRL+T",
            "key:CTRL+P",
            "key:CTRL+R",
            "key:CTRL+H",
            "key:CTRL+O",
            "key:CTRL+ENTER",
            "key:SHIFT+ENTER",
            "key:CTRL+SHIFT+S",
            "key:CTRL+SHIFT+Z",
            "key:CTRL+SHIFT+T",
            "key:ALT+LEFT",
            "key:ALT+RIGHT",
            "key:F12",
            "key:a",
            "text:你好 RemoteOps鼠标测试文件! 🚀",
        ] {
            assert!(is_supported_input(valid), "expected supported: {valid}");
        }
        assert!(!is_supported_input("key:"));
        assert!(!is_supported_input("key:CTRL+ALT+DEL"));
        assert!(!is_supported_input("key:F13"));
        assert!(!is_supported_input("keyboard:ENTER"));
        assert!(!is_supported_input("text:"));
        assert!(!is_supported_input("text:line1\nline2"));
        assert!(!is_supported_input("text:bad\x00char"));
        assert!(!is_supported_input(&format!("text:{}", "a".repeat(4_097))));
        assert!(is_supported_input(&format!("text:{}", "中".repeat(4_096))));
    }

    #[cfg(windows)]
    #[test]
    fn uia_actions_cover_all_standard_patterns() {
        for action in [
            "invoke",
            "click",
            "submit",
            "press_enter",
            "toggle",
            "select",
            "expand",
            "collapse",
            "scroll_up",
            "scroll_down",
        ] {
            assert!(is_supported_uia_action(action), "{action}");
        }
        assert!(!is_supported_uia_action("delete"));
        assert!(!is_supported_uia_action(""));
    }

    #[cfg(windows)]
    #[test]
    fn native_win32_abi_and_safety_helpers_are_valid() {
        let ptr_size = std::mem::size_of::<usize>();
        let expected_input = if ptr_size == 8 { 40 } else { 28 };
        assert_eq!(
            windows_native::selftest::input_struct_size(),
            expected_input
        );
        assert_eq!(
            windows_native::selftest::gui_thread_info_size(),
            24 + 6 * ptr_size
        );
        let dpi = windows_native::selftest::dpi();
        assert!((72..=960).contains(&dpi), "unexpected dpi: {dpi}");
        assert!(windows_native::selftest::rejects_control_char());
    }

    #[cfg(windows)]
    #[test]
    fn focus_window_verification_handles_restored_window_fingerprint_change() {
        let window = remoteops_domain::VisualWindow {
            window_id: "0x12ab".to_owned(),
            process_id: 4242,
            process_name: "notepad".to_owned(),
            title: "记事本".to_owned(),
            automation_id: None,
            session_id: "1".to_owned(),
            left: 100,
            top: 100,
            width: 800,
            height: 600,
            fingerprint: "restored-fingerprint".to_owned(),
        };
        let observation = VisualObservation {
            request_id: RequestId::new(),
            session_id: SessionId::new(),
            provider_instance_id: "test".to_owned(),
            state: remoteops_domain::VisualSessionState::Ready,
            windows: vec![window],
            displays: Vec::new(),
            active_window_fingerprint: Some("restored-fingerprint".to_owned()),
            ui_tree: None,
            screenshot_base64: None,
            screenshot_width: None,
            screenshot_height: None,
            screenshot_scale_percent: None,
            cursor_x: None,
            cursor_y: None,
            redacted: false,
        };
        assert!(focus_window_verified(
            &observation,
            "0x12AB",
            4242,
            "1",
            "minimized-old-fingerprint"
        ));
        assert!(!focus_window_verified(
            &observation,
            "0x9999",
            4242,
            "1",
            "minimized-old-fingerprint"
        ));
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "需要已登录的 Windows 交互桌面；仅做只读观察"]
    async fn native_interactive_observation_reports_windows_and_uia_diagnostics() {
        let provider = WindowsVisualProvider::default();
        let started = std::time::Instant::now();
        let observation = provider
            .observe(RequestId::new(), SessionId::new(), true, true, None)
            .await
            .unwrap();
        let elapsed_ms = started.elapsed().as_millis();
        assert_eq!(observation.provider_instance_id, "windows-native-desktop");
        assert_eq!(
            observation.state,
            remoteops_domain::VisualSessionState::Ready
        );
        assert_ne!(observation.windows, Vec::new());
        assert!(observation.active_window_fingerprint.is_some());
        assert!(observation.screenshot_base64.is_some());
        let tree = observation.ui_tree.unwrap();
        assert!(tree["diagnostics"]["process_session_id"].as_u64().unwrap() > 0);
        assert_eq!(tree["diagnostics"]["window_station"], "WinSta0");
        assert_eq!(tree["diagnostics"]["apartment_state"], "STA");
        assert_eq!(
            tree["available"], true,
            "UIA 不可用原因：{}",
            tree["reason"]
        );
        assert_eq!(tree["target_fingerprint"].as_str().unwrap().len(), 64);
        assert!(elapsed_ms < 5_000, "原生观察耗时过长：{elapsed_ms}ms");
        provider.stop(SessionId::new()).await.unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn effect_verification_rejects_noop_failed_tree_and_changed_window() {
        let mut before = MockVisualProvider
            .observe(RequestId::new(), SessionId::new(), false, true, None)
            .await
            .expect("测试观察应成功");
        before.active_window_fingerprint = Some("target".into());
        before.ui_tree = Some(serde_json::json!({"available":true,"children":[]}));
        assert!(!observed_uia_change(&before, &before));
        let mut metadata_only = before.clone();
        metadata_only.ui_tree.as_mut().unwrap()["upstream"] =
            serde_json::json!({"snapshot":"Cursor Position: (100, 200)"});
        assert!(!observed_uia_change(&before, &metadata_only));
        metadata_only.ui_tree.as_mut().unwrap()["diagnostics"] =
            serde_json::json!({"capture_ms":50});
        assert!(!observed_uia_change(&before, &metadata_only));
        let mut after = before.clone();
        after.ui_tree = Some(serde_json::json!({"available":true,"children":[{"name":"menu"}]}));
        assert!(observed_uia_change(&before, &after));
        after.active_window_fingerprint = Some("different-window".into());
        assert!(!observed_uia_change(&before, &after));
        after
            .active_window_fingerprint
            .clone_from(&before.active_window_fingerprint);
        after.ui_tree = Some(serde_json::json!({"available":false,"reason":"timeout"}));
        assert!(!observed_uia_change(&before, &after));
    }

    #[tokio::test]
    async fn mock_provider_returns_redacted_observation_and_verified_action() {
        let provider = MockVisualProvider;
        let session_id = SessionId::new();
        let observation = provider
            .observe(RequestId::new(), session_id, true, true, None)
            .await
            .expect("mock observation should succeed");
        assert!(observation.redacted);
        assert!(observation.screenshot_base64.is_some());
        assert!(observation.ui_tree.is_some());

        let focused = provider
            .focus_window(RequestId::new(), session_id, "window")
            .await
            .expect("mock focus_window should succeed");
        assert!(focused.action_sent);
        assert!(focused.effect_verified);

        let target = VisualTarget::Control {
            window_fingerprint: "window".to_owned(),
            automation_id: Some("ok".to_owned()),
            name: Some("OK".to_owned()),
            control_type: Some("button".to_owned()),
            target_fingerprint: "control".to_owned(),
        };
        let result = provider
            .invoke(RequestId::new(), session_id, &target, "invoke")
            .await
            .expect("mock invoke should succeed");
        assert!(result.action_sent);
        assert!(result.effect_verified);
    }

    #[cfg(windows)]
    #[test]
    fn foreground_window_switch_counts_as_observable_effect() {
        fn observation(fingerprint: Option<&str>) -> VisualObservation {
            VisualObservation {
                request_id: RequestId::new(),
                session_id: SessionId::new(),
                provider_instance_id: "test".to_owned(),
                state: remoteops_domain::VisualSessionState::Ready,
                windows: Vec::new(),
                displays: Vec::new(),
                active_window_fingerprint: fingerprint.map(str::to_owned),
                ui_tree: None,
                screenshot_base64: None,
                screenshot_width: None,
                screenshot_height: None,
                screenshot_scale_percent: None,
                cursor_x: None,
                cursor_y: None,
                redacted: false,
            }
        }
        assert!(foreground_window_switched(
            &observation(Some("before-window")),
            &observation(Some("after-window"))
        ));
        assert!(!foreground_window_switched(
            &observation(Some("before-window")),
            &observation(None)
        ));
        assert!(!foreground_window_switched(
            &observation(None),
            &observation(Some("after-window"))
        ));
        assert!(!foreground_window_switched(
            &observation(Some("same-window")),
            &observation(Some("same-window"))
        ));
    }

    #[cfg(windows)]
    #[test]
    fn popup_appearance_counts_as_observable_effect() {
        let tree = |popups: serde_json::Value| {
            serde_json::json!({
                "available": true,
                "name": "Temp - 文件资源管理器",
                "children": [{"name": "项目视图"}],
                "popups": popups
            })
        };
        let make = |ui: serde_json::Value| VisualObservation {
            request_id: RequestId::new(),
            session_id: SessionId::new(),
            provider_instance_id: "test".to_owned(),
            state: remoteops_domain::VisualSessionState::Ready,
            windows: Vec::new(),
            displays: Vec::new(),
            active_window_fingerprint: Some("window".to_owned()),
            ui_tree: Some(ui),
            screenshot_base64: None,
            screenshot_width: None,
            screenshot_height: None,
            screenshot_scale_percent: None,
            cursor_x: None,
            cursor_y: None,
            redacted: false,
        };
        let closed = make(tree(serde_json::json!([])));
        let opened = make(tree(
            serde_json::json!([{"name": "打开", "control_type": "ControlType.MenuItem"}]),
        ));
        assert!(observed_uia_change(&closed, &opened));
        assert!(!observed_uia_change(&closed, &closed.clone()));
    }

    #[cfg(windows)]
    #[test]
    fn action_observation_compacts_large_ui_tree_while_keeping_transient_popups() {
        let mut children = Vec::new();
        for idx in 0..200 {
            children.push(serde_json::json!({
                "name": format!("文件_{idx}.txt"),
                "control_type": "ControlType.ListItem",
                "target_fingerprint": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "rect": {"x": 100, "y": 100 + idx * 24, "width": 300, "height": 22}
            }));
        }
        let mut obs = VisualObservation {
            request_id: RequestId::new(),
            session_id: SessionId::new(),
            provider_instance_id: "windows-native-desktop".to_owned(),
            state: remoteops_domain::VisualSessionState::Ready,
            windows: Vec::new(),
            displays: Vec::new(),
            active_window_fingerprint: Some("win-fp".to_owned()),
            ui_tree: Some(serde_json::json!({
                "available": true,
                "provider": "windows-native-uia",
                "name": "Temp - 文件资源管理器",
                "children": children,
                "popups": [
                    {
                        "name": "上下文",
                        "control_type": "ControlType.Menu",
                        "popup": true,
                        "children": [{"name": "删除", "control_type": "ControlType.MenuItem"}]
                    },
                    {
                        "name": "任务栏",
                        "control_type": "ControlType.Pane",
                        "popup": true,
                        "children": [{"name": "开始", "automation_id": "StartButton"}]
                    }
                ]
            })),
            screenshot_base64: None,
            screenshot_width: None,
            screenshot_height: None,
            screenshot_scale_percent: None,
            cursor_x: Some(120),
            cursor_y: Some(140),
            redacted: false,
        };
        let before_bytes = serde_json::to_string(&obs.ui_tree).unwrap().len();
        assert!(before_bytes > 20_000);

        compact_action_observation_ui_tree(&mut obs);
        let compact = obs.ui_tree.expect("应保留精简摘要");
        let after_bytes = serde_json::to_string(&compact).unwrap().len();
        assert!(after_bytes < 1_024, "精简后摘要过大：{after_bytes} B");
        assert_eq!(compact["available"], true);
        assert_eq!(compact["omitted_for_brevity"], true);
        assert_eq!(compact["popup_count"], 2);
        assert!(compact.get("children").is_none());
        let popups = compact["popups"].as_array().expect("应保留右键菜单弹窗");
        assert_eq!(popups.len(), 1);
        assert_eq!(popups[0]["name"], "上下文");
    }
}
