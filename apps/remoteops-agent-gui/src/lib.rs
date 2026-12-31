//! Shared GUI host. Products supply configuration and optional presentation components.
pub use eframe::egui;
pub use remoteops_product::{EndpointPolicy, ProductProfile};
pub mod extension;
pub use extension::{
    ConnectionPhase, EffectiveControl, ExtensionMode, ExtensionSlot, GuiAction, GuiEvent,
    GuiExtension, GuiLayout, GuiOptions, GuiSnapshot,
};
pub mod activity;
mod console_startup;
mod renderer_startup;
use renderer_startup::GuiOutcome;
static DIAGNOSTIC_PRODUCT: std::sync::OnceLock<ProductProfile> = std::sync::OnceLock::new();

use std::{
    backtrace::Backtrace,
    collections::{BTreeSet, VecDeque},
    env,
    fmt::Write as _,
    io::Write as _,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, Sender},
    thread::JoinHandle,
    time::{Duration, Instant},
};

pub mod appearance;
use appearance::{Appearance, Palette};
mod ui_kit;
use ui_kit::Tone;

use chrono::{DateTime, Local, Utc};
use clap::{CommandFactory, FromArgMatches, Parser};
use eframe::egui::{
    Align, Align2, Color32, CornerRadius, FontDefinitions, FontFamily, Frame, Grid, Layout, Margin,
    RichText, Stroke, Vec2, ViewportCommand,
};
use egui_phosphor::regular as icons;
use remoteops_agent::{
    AgentConfig, AgentControllerBinding, AgentEvent, AgentLogLevel, AgentOperationLog,
    AgentOperationState, AgentPermissionControl, AgentRuntimeOptions, BoundedAgentEventReceiver,
    BoundedAgentEventSender as AgentEventSender, active_agent_config_path, bounded_agent_events,
    initialize_tracing, run_agent_with_bounded_scoped_options,
};
use remoteops_domain::{AgentInstanceId, Capability, CapabilitySet, RequestId};
use remoteops_i18n::{Language, Translator};
use remoteops_protocol::{
    ControlSource, ControllerControlMode, ControllerKind, SessionControlState, connect_tls,
    load_native_client_config, load_pinned_client_config, probe_server_certificate,
};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

/// 首次设置页使用的固定窗口内部尺寸。
const SETUP_WINDOW_SIZE: Vec2 = Vec2::new(640.0, 330.0);
/// 日常运行页使用的固定窗口内部尺寸。
const RUNNING_WINDOW_SIZE: Vec2 = Vec2::new(500.0, 375.0);
/// Windows 后台进程创建标志，避免权限探测弹出控制台窗口。
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// 同一亮暗主题下原生标题栏同步失败时的最大连续重试次数，避免不支持 DWM 的旧系统每帧重复调用。
const MAX_TITLEBAR_SYNC_ATTEMPTS: u8 = 5;
/// 日志在内存中保留的最大条目数。
const MAX_OPERATION_LOGS: usize = 1_000;
/// 每帧最多消费的后台事件数，避免大量输出阻塞界面。
const MAX_EVENTS_PER_FRAME: usize = 200;

/// 原生窗口和界面标题使用的 `RemoteOps` 品牌图标。
const BRAND_ICON_PNG: &[u8] = include_bytes!("../../../assets/brand/remoteops-mark.png");

/// 原生标题统一显示本地化名称和产品自身版本，未提供版本时只保留名称。
fn agent_window_title(translator: &Translator, profile: &ProductProfile) -> String {
    let title = translator.text("app.agent_title");
    let version = profile.version.trim();
    if version.is_empty() {
        title
    } else {
        format!("{title} v{version}")
    }
}

/// 从仓库品牌资源加载原生窗口图标。
fn brand_icon_data() -> egui::IconData {
    eframe::icon_data::from_png_bytes(BRAND_ICON_PNG).expect("RemoteOps 品牌图标必须是有效 PNG")
}

/// 清理 Windows 扩展路径前缀，便于在有限空间中向用户展示。
fn display_transfer_path(path: &Path) -> String {
    let value = path.display().to_string();
    value.strip_prefix(r"\\?\UNC\").map_or_else(
        || value.strip_prefix(r"\\?\").unwrap_or(&value).to_owned(),
        |unc| format!(r"\\{unc}"),
    )
}

/// 仅在非显式配置且便携配置文件尚未存在时允许回退写入用户目录，避免只读便携文件在下次启动时遮蔽已保存配置。
fn should_allow_portable_fallback(path: &Path, portable: &Path, explicit_config: bool) -> bool {
    !(explicit_config || path == portable && portable.is_file())
}

/// 按产品规则保存配置文件；已有只读便携文件时拒绝静默回退到不会被优先加载的用户目录。
fn save_config_for_product(
    config: &AgentConfig,
    profile: &ProductProfile,
    path: &Path,
    explicit_config: bool,
    translator: &Translator,
) -> anyhow::Result<PathBuf> {
    let portable = if profile.legacy_remoteops_paths {
        remoteops_agent::default_agent_config_path()
    } else {
        profile.paths().portable_config
    };
    let existing_portable = !explicit_config && path == portable && portable.is_file();
    let allow_fallback = should_allow_portable_fallback(path, &portable, explicit_config);
    config
        .save_for_product(profile, path, allow_fallback)
        .map_err(|error| {
            if existing_portable {
                anyhow::anyhow!(
                    "{}",
                    translator.text_with(
                        "agent.error.portable_readonly",
                        &[
                            ("path", &path.display().to_string()),
                            ("error", &format!("{error:#}")),
                        ],
                    )
                )
            } else {
                error
            }
        })
}

/// 使用当前系统的文件管理器打开传输目录。
fn open_directory(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    let mut command = std::process::Command::new("explorer.exe");
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = std::process::Command::new("xdg-open");
    command.arg(path).spawn().map(|_| ())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LogFilter {
    All,
    Running,
    Success,
    Error,
    Info,
}

impl LogFilter {
    fn matches(self, level: AgentLogLevel) -> bool {
        match self {
            Self::All => true,
            Self::Running => level == AgentLogLevel::Running,
            Self::Success => level == AgentLogLevel::Success,
            Self::Error => level == AgentLogLevel::Error,
            Self::Info => level == AgentLogLevel::Info,
        }
    }
}

/// 计算一组内容在指定宽度内水平居中所需的左侧留白。
fn centered_left_padding(available_width: f32, content_width: f32) -> f32 {
    ((available_width - content_width) / 2.0).max(0.0)
}

/// 将日志写入有界内存视图，并在抽屉关闭时累计未读数量。
fn store_operation_log(
    logs: &mut VecDeque<AgentOperationLog>,
    log: AgentOperationLog,
    drawer_open: bool,
    unread: &mut usize,
) {
    if let Some(repetition) = log.repetition
        && let Some(existing) = logs.iter_mut().find(|item| {
            item.repetition
                .is_some_and(|value| value.record_id == repetition.record_id)
        })
    {
        *existing = log;
        return;
    }
    if logs.len() >= MAX_OPERATION_LOGS {
        logs.pop_front();
    }
    logs.push_back(log);
    if !drawer_open {
        *unread = unread.saturating_add(1);
    }
}

/// 以零 unsafe 方式从 eframe 创建上下文提取 Windows 原生窗口句柄（用于方案 A+ 标题栏染色）。
#[cfg(target_os = "windows")]
fn native_window_hwnd(cc: &eframe::CreationContext<'_>) -> Option<isize> {
    use winit::raw_window_handle::{HasWindowHandle as _, RawWindowHandle};

    match cc.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

/// 非 Windows 平台不需要同步 Win32 DWM 标题栏配色。
#[cfg(not(target_os = "windows"))]
fn native_window_hwnd(_cc: &eframe::CreationContext<'_>) -> Option<isize> {
    None
}

/// 被控端 GUI 的可选调试参数；正式使用时无需传参。
#[derive(Debug, Parser)]
#[command(version, about = "RemoteOps Windows Field Agent GUI")]
struct Args {
    /// Agent JSON 配置文件；默认读取用户本地 `RemoteOps` 目录。
    #[arg(long, env = "REMOTEOPS_AGENT_CONFIG")]
    config: Option<PathBuf>,
    /// Relay TLS 地址。
    #[arg(long, env = "REMOTEOPS_RELAY")]
    relay: Option<String>,
    /// Relay 证书中的 DNS 名称或 IP。
    #[arg(long, env = "REMOTEOPS_SERVER_NAME")]
    server_name: Option<String>,
    /// Relay 自签名 CA 证书；正式公网环境不需要。
    #[arg(long, env = "REMOTEOPS_CA_CERT")]
    ca_cert: Option<PathBuf>,
    /// 已由本地用户确认的 Relay 叶证书 SHA-256 指纹。
    #[arg(long, env = "REMOTEOPS_TLS_FINGERPRINT")]
    tls_fingerprint: Option<String>,
    /// 断线后的重试间隔。
    #[arg(long, env = "REMOTEOPS_RETRY_SECONDS")]
    retry_seconds: Option<u64>,
    /// 文件交换目录。
    #[arg(long, env = "REMOTEOPS_TRANSFER_ROOT")]
    transfer_root: Option<PathBuf>,
    /// Agent 身份和恢复令牌状态文件。
    #[arg(long, env = "REMOTEOPS_AGENT_STATE_FILE")]
    state_file: Option<PathBuf>,
    /// 使用虚构状态启动，仅用于视觉验收。
    #[arg(long)]
    demo: bool,
    /// 界面语言；优先级低于已保存的 GUI 设置。
    #[arg(long, env = "REMOTEOPS_LANG")]
    lang: Option<Language>,
    /// 在控制台运行同一产品，禁用窗口、截图和桌面输入。
    #[arg(long, conflicts_with = "demo")]
    cli: bool,
    /// 显式固定图形渲染器；Windows 默认先尝试 DirectX 12，启动失败时回退 Glow。
    #[arg(long, env = "REMOTEOPS_RENDERER", default_value_t = default_renderer())]
    renderer: eframe::Renderer,
    /// 仅默认选择允许自动回退，显式命令行或产品环境变量保持原意。
    #[arg(skip)]
    automatic_renderer: bool,
    #[arg(skip)]
    test_key_fingerprint: Option<String>,
}

#[derive(Default)]
struct ControlUi {
    config: Option<AgentConfig>,
    open: bool,
    confirm_default: bool,
    confirm_local: bool,
    pending: Option<(RequestId, Instant)>,
    // 保留超时请求标识，允许迟到的权威确认修复失败显示。
    last_request: Option<RequestId>,
    error: Option<String>,
}

/// 被控端 GUI 保存的非敏感界面设置。
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct AgentGuiSettings {
    /// 用户选择的界面语言。
    language: Option<Language>,
    /// 外观设置；旧版设置缺少此字段时跟随系统。
    #[serde(
        default,
        deserialize_with = "read_appearance",
        serialize_with = "write_appearance"
    )]
    appearance: Option<Appearance>,
}

impl Args {
    fn parse_for<I, T>(profile: &ProductProfile, input: I) -> anyhow::Result<Self>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        let help_translator = Translator::new(Language::detect_system());
        let mut command = Self::command()
            .name(profile.id.clone())
            .about(profile.name.clone())
            .after_help(help_translator.text("agent.cli.help_test_key"));
        if !profile.version.is_empty() {
            command = command.version(profile.version.clone());
        }
        for (id, suffix) in [
            ("config", "AGENT_CONFIG"),
            ("relay", "RELAY"),
            ("server_name", "SERVER_NAME"),
            ("ca_cert", "CA_CERT"),
            ("tls_fingerprint", "TLS_FINGERPRINT"),
            ("retry_seconds", "RETRY_SECONDS"),
            ("transfer_root", "TRANSFER_ROOT"),
            ("state_file", "AGENT_STATE_FILE"),
            ("lang", "LANG"),
            ("renderer", "RENDERER"),
        ] {
            command = command.mut_arg(id, |arg| {
                arg.env(format!("{}_{}", profile.env_prefix, suffix))
            });
        }
        let matches = command.try_get_matches_from(input)?;
        let mut args = Self::from_arg_matches(&matches)?;
        args.automatic_renderer = cfg!(target_os = "windows")
            && matches.value_source("renderer") == Some(clap::parser::ValueSource::DefaultValue);
        Ok(args)
    }
    fn merge(&self, profile: &ProductProfile) -> anyhow::Result<AgentConfig> {
        let mut config = AgentConfig::load_file_with_profile(self.config.as_deref(), profile)?
            .resolve_product(profile, None)?;
        let old = (config.relay.clone(), config.server_name.clone());
        if let Some(relay) = &self.relay {
            if *relay != config.relay {
                config.server_name.clear();
            }
            config.relay.clone_from(relay);
        }
        if let Some(name) = &self.server_name {
            config.server_name.clone_from(name);
        }
        if self.demo && config.relay.trim().is_empty() {
            config.relay = "demo.invalid:7443".into();
            config.server_name = "demo.invalid".into();
        }
        // 显式身份路径也先参与合并，再由产品和端点统一派生隔离文件。
        if let Some(value) = &self.state_file {
            config.state_file.clone_from(value);
        }
        config = config.resolve_product(profile, Some((&old.0, &old.1)))?;
        if self.state_file.is_some() {
            // 通用版显式路径也保持隔离，保存配置后重启不会退回未隔离的旧文件。
            config.isolate_state_file(profile);
        }
        if let Some(value) = &self.ca_cert {
            config.ca_cert = Some(value.clone());
        }
        if let Some(value) = &self.tls_fingerprint {
            config.tls_fingerprint = Some(value.clone());
        }
        if let Some(value) = self.retry_seconds {
            config.retry_seconds = value;
        }
        if let Some(value) = &self.transfer_root {
            config.transfer_root.clone_from(value);
        }
        Ok(config)
    }
    #[cfg(test)]
    fn into_startup(self) -> StartupState {
        self.into_product_startup(&ProductProfile::default())
    }
    fn into_product_startup(self, profile: &ProductProfile) -> StartupState {
        let path = self
            .config
            .clone()
            .unwrap_or_else(|| AgentConfig::product_config_path(profile));
        let merged = self.merge(profile);
        if let Ok(config) = &merged
            && config.relay.trim().is_empty()
        {
            return StartupState::Setup(AgentSetupForm::new(
                config.clone(),
                path,
                self.config.is_some(),
                None,
            ));
        }
        match merged.and_then(AgentConfig::normalize_and_validate) {
            Ok(config) => StartupState::Ready {
                config,
                config_path: path,
                explicit_config: self.config.is_some(),
                demo: self.demo,
            },
            Err(error) => {
                let mut config =
                    AgentConfig::load_file_with_profile(self.config.as_deref(), profile)
                        .unwrap_or_else(|_| AgentConfig::for_product(profile));
                if profile.endpoint.is_fixed() {
                    let old = (config.relay.clone(), config.server_name.clone());
                    let (relay, name) = profile.endpoint.endpoint();
                    relay.clone_into(&mut config.relay);
                    name.clone_into(&mut config.server_name);
                    config = config
                        .resolve_product(profile, Some((&old.0, &old.1)))
                        .unwrap_or_else(|_| AgentConfig::for_product(profile));
                }
                StartupState::Setup(AgentSetupForm::new(
                    config,
                    path,
                    self.config.is_some(),
                    Some(error.to_string()),
                ))
            }
        }
    }
}

/// Resolve product inputs without opening a window or connecting to any endpoint.
/// # Errors
/// Returns parse, configuration, policy, and validation failures.
pub fn resolve_config<I, T>(profile: &ProductProfile, input: I) -> anyhow::Result<AgentConfig>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    Args::parse_for(profile, input)?
        .merge(profile)?
        .normalize_and_validate()
}

/// Agent GUI 首次启动后的配置分支。
enum StartupState {
    /// 已获得有效配置，可以开始连接。
    Ready {
        /// 合并后的 Agent 配置。
        config: AgentConfig,
        /// 保存证书指纹时使用的配置路径。
        config_path: PathBuf,
        /// 是否由用户显式指定配置路径。
        explicit_config: bool,
        /// 是否运行视觉演示。
        demo: bool,
    },
    /// 缺少或无法读取配置，需要本地用户处理。
    Setup(AgentSetupForm),
}

/// Agent GUI 首次配置表单。
struct AgentSetupForm {
    /// 表单保存时复用的默认目录和权限配置。
    base_config: AgentConfig,
    /// 计划写入的配置文件路径。
    config_path: PathBuf,
    /// 是否由用户显式指定配置路径。
    explicit_config: bool,
    /// Relay TLS 地址。
    relay: String,
    /// 当前配置错误。
    error: Option<String>,
}

impl AgentSetupForm {
    fn new(
        base_config: AgentConfig,
        config_path: PathBuf,
        explicit_config: bool,
        error: Option<String>,
    ) -> Self {
        Self {
            relay: base_config.relay.clone(),
            base_config,
            config_path,
            explicit_config,
            error,
        }
    }

    fn build_config(&self) -> anyhow::Result<AgentConfig> {
        let mut config = self.base_config.clone();
        if config.relay.trim() != self.relay.trim() {
            config.server_name.clear();
        }
        config.relay.clone_from(&self.relay);
        config.normalize_and_validate()
    }
}

/// TLS 预检线程返回给 GUI 的状态。
enum TrustBootstrapEvent {
    /// 当前配置可按既定信任策略启动。
    Ready(AgentConfig),
    /// 服务端证书不在系统信任链内或固定指纹已经变化。
    ConfirmationRequired {
        /// 等待用户确认的 Agent 配置。
        config: AgentConfig,
        /// 当前服务端叶证书 SHA-256 指纹。
        fingerprint: String,
        /// 触发确认的原始 TLS 错误。
        reason: String,
    },
    /// TLS 预检线程无法启动。
    Failed(String),
}

/// GUI 当前等待本地用户确认的证书。
struct CertificateConfirmation {
    /// 等待继续启动的 Agent 配置。
    config: AgentConfig,
    /// 当前服务端叶证书 SHA-256 指纹。
    fingerprint: String,
    /// 触发确认的 TLS 错误。
    reason: String,
    /// 保存失败时展示的错误。
    save_error: Option<String>,
}

/// 本地用户对未知证书的决定。
#[derive(Clone, Copy)]
enum CertificateAction {
    /// 取消本次连接。
    Cancel,
    /// 仅在当前进程中固定该证书。
    ContinueOnce,
    /// 固定证书并写入 Agent 配置。
    TrustAndSave,
}

/// GUI 当前呈现的连接阶段。
#[derive(Clone, Debug)]
enum UiStatus {
    /// 正在初始化本机能力。
    Starting,
    /// 正在连接 Relay。
    Connecting,
    /// 已连接 Relay，等待工程师输入控制码。
    Waiting,
    /// 已有控制端与 Agent 绑定。
    Controlled,
    /// 连接中断后自动恢复。
    Reconnecting(String),
    /// Agent 已停止。
    Stopped,
    /// Agent 无法继续运行。
    Failed(String),
}

impl UiStatus {
    /// 返回状态辅助说明。
    fn detail(&self) -> Option<&str> {
        match self {
            Self::Reconnecting(message) | Self::Failed(message) => Some(message),
            _ => None,
        }
    }
}

/// 将请求标识压缩为末尾短串，便于并发日志快速区分。
fn short_request_id(request_id: &RequestId) -> String {
    let value = request_id.as_uuid().simple().to_string();
    value.chars().skip(value.len().saturating_sub(8)).collect()
}

/// 被控端窗口状态。
#[allow(clippy::struct_excessive_bools)]
#[allow(dead_code)]
struct RemoteOpsAgentApp {
    profile: ProductProfile,
    test_key_fingerprint: Option<String>,
    options: GuiOptions,
    activity: activity::ActivityModel,
    event_epoch: Option<u64>,
    logo: Option<egui::TextureHandle>,
    /// 当前进程的运行诊断日志。
    diagnostics: StartupDiagnostics,
    /// 向后台 Agent 发送生命周期事件的通道。
    event_sender: AgentEventSender,
    /// 后台 Agent 发来的生命周期事件。
    events: BoundedAgentEventReceiver,
    /// 已报告的界面省略记录数，与重复累计次数分开统计。
    reported_dropped: u64,
    /// TLS 预检线程发送状态的通道。
    trust_sender: Sender<TrustBootstrapEvent>,
    /// TLS 预检线程返回的状态。
    trust_events: Receiver<TrustBootstrapEvent>,
    /// 通知后台 Agent 停止。
    shutdown: watch::Sender<bool>,
    /// 后台线程句柄；进程退出时由操作系统完成最终回收。
    worker: Option<JoinHandle<()>>,
    /// TLS 预检线程句柄。
    trust_worker: Option<JoinHandle<()>>,
    /// 首次运行配置表单。
    setup: Option<AgentSetupForm>,
    /// 当前 Agent 配置文件路径。
    config_path: PathBuf,
    /// 当前配置路径是否由用户显式指定。
    explicit_config: bool,
    /// 等待本地用户确认的自签名或变化证书。
    certificate_confirmation: Option<CertificateConfirmation>,
    /// 当前连接状态。
    status: UiStatus,
    /// 当前 Agent 标识。
    agent_instance_id: Option<AgentInstanceId>,
    /// 当前 Relay 地址。
    relay: String,
    /// 文件交换目录。
    transfer_root: Option<PathBuf>,
    /// 本机检测到的能力。
    capabilities: CapabilitySet,
    /// 当前临时控制码。
    pairing_code: Option<String>,
    /// 当前控制码的 Relay 租约到期时间。
    pairing_code_expires_at: Option<DateTime<Utc>>,
    /// Relay 公告的可更新版本号。
    latest_update: Option<String>,
    /// 当前活动控制端数量。
    active_connections: usize,
    /// 当前 Owner、Controller 类型和权限绑定。
    controller_bindings: Vec<AgentControllerBinding>,
    /// 最近的远程操作日志，按时间顺序保留有限条目。
    operation_logs: VecDeque<AgentOperationLog>,
    // 按请求标识跟踪执行状态，独立于日志级别和历史记录。
    running_operations: BTreeSet<RequestId>,
    // 最近一次明确完成或失败的操作及接收时间。
    last_operation_result: Option<(AgentOperationState, DateTime<Utc>)>,
    /// 是否打开右侧日志覆盖抽屉。
    log_drawer_open: bool,
    /// 日志抽屉当前筛选级别。
    log_filter: LogFilter,
    /// 抽屉关闭期间新增的日志数量。
    log_unread: usize,
    /// 与后台运行时共享的 Agent 本地权限控制器。
    permission_control: AgentPermissionControl,
    // 语言选择与真实 Agent 后台共享。
    ui_language: remoteops_agent::AgentUiLanguage,
    control_ui: ControlUi,
    /// 当前进程是否已提升权限。
    elevated: Option<bool>,
    /// 共享界面翻译器。
    translator: Translator,
    /// 用户选择的外观。
    appearance: Appearance,
    /// 外部语言包路径。
    language_file: Option<PathBuf>,
    /// 是否展示停止确认框。
    show_stop_confirmation: bool,
    /// 是否展示高级设置框。
    show_advanced_settings: bool,
    // 资源来源与白名单的编辑状态。
    resource_settings: ResourceSettings,
    /// 最近一次打开传输目录时的错误。
    transfer_root_open_error: Option<String>,
    /// 是否允许本次窗口关闭请求直接执行。
    allow_close: bool,
    /// 复制成功提示的截止时间。
    copied_until: Option<Instant>,
    /// 上一次应用窗口尺寸时是否处于首次配置页。
    layout_is_setup: Option<bool>,
    /// 启动窗口等待稳定外框并完成居中的状态。
    window_centering: WindowCenteringState,
    // 原生窗口句柄（仅 Windows 11 DWM 方案 A+ 标题栏配色同步使用）。
    native_hwnd: Option<isize>,
    // 记录最近一次已成功同步到原生标题栏的亮暗态，仅成功时写入缓存。
    applied_titlebar_dark: Option<bool>,
    // 同一目标亮暗态下连续同步失败次数，超过上限后停止在老系统上无效重试。
    titlebar_sync_failures: (Option<bool>, u8),
}

/// 资源来源编辑草稿；保存后在下一次连接生效。
#[derive(Default)]
struct ResourceSettings {
    // 设置窗口是否打开。
    open: bool,
    // 清单完整地址，空白表示关闭。
    index_url: String,
    // 每行一个明确的 HTTPS 来源。
    allowed_origins: String,
    // 最近一次校验或保存错误。
    error: Option<String>,
}

/// 启动窗口的居中校准状态。
enum WindowCenteringState {
    /// 等待窗口外框尺寸稳定。
    Waiting {
        /// 是否已记录启动窗口的 DPI 与外框信息。
        metrics_recorded: bool,
        /// 上一帧原生窗口外框尺寸。
        previous_outer_size: Option<Vec2>,
        /// 防止异常 DPI 或 RDP 尺寸导致永久高频重绘。
        attempts: u16,
    },
    /// 已使用最终外框完成居中。
    Complete,
}

impl Default for WindowCenteringState {
    fn default() -> Self {
        Self::Waiting {
            metrics_recorded: false,
            previous_outer_size: None,
            attempts: 0,
        }
    }
}

impl RemoteOpsAgentApp {
    /// 创建窗口并启动真实或演示后台。
    #[allow(clippy::too_many_lines)]
    fn new(
        cc: &eframe::CreationContext<'_>,
        startup: StartupState,
        requested_language: Option<Language>,
        diagnostics: StartupDiagnostics,
        profile: ProductProfile,
        options: GuiOptions,
        test_key_fingerprint: Option<String>,
    ) -> Self {
        configure_fonts(&cc.egui_ctx);
        install_style(&cc.egui_ctx);
        let saved_settings = cc
            .storage
            .and_then(|storage| {
                eframe::get_value::<AgentGuiSettings>(storage, "remoteops_agent_gui_settings")
            })
            .unwrap_or_default();
        let language = saved_settings
            .language
            .or(requested_language)
            .unwrap_or_else(Language::detect_system);
        let language_file =
            std::env::var_os(format!("{}_LANG_FILE", profile.env_prefix)).map(PathBuf::from);
        let mut translator = Translator::new(language);
        if let Some(path) = &language_file {
            let _ = translator.overlay_file(path);
        }
        apply_product_texts(&mut translator, &profile, &options);
        cc.egui_ctx
            .send_viewport_cmd(ViewportCommand::Title(agent_window_title(
                &translator,
                &profile,
            )));
        saved_settings
            .appearance
            .unwrap_or(options.appearance)
            .apply(&cc.egui_ctx);
        let (runtime_event_sender, events) = bounded_agent_events(1024);
        let repaint_context = cc.egui_ctx.clone();
        let runtime_event_sender =
            runtime_event_sender.with_wakeup(move || repaint_context.request_repaint());
        let (trust_sender, trust_events) = mpsc::channel();
        let (shutdown, _) = watch::channel(false);
        let appearance = saved_settings.appearance.unwrap_or(options.appearance);
        let logo = options
            .icon_png
            .and_then(|bytes| eframe::icon_data::from_png_bytes(bytes).ok())
            .map(|icon| {
                cc.egui_ctx.load_texture(
                    "product-logo",
                    egui::ColorImage::from_rgba_unmultiplied(
                        [icon.width as usize, icon.height as usize],
                        &icon.rgba,
                    ),
                    egui::TextureOptions::LINEAR,
                )
            });
        let ui_language = remoteops_agent::AgentUiLanguage::default();
        ui_language.set(target_ui_language(language));
        let mut app = Self {
            profile,
            test_key_fingerprint,
            options,
            activity: activity::ActivityModel::default(),
            event_epoch: None,
            logo,
            diagnostics,
            event_sender: runtime_event_sender,
            events,
            reported_dropped: 0,
            trust_sender,
            trust_events,
            shutdown,
            worker: None,
            trust_worker: None,
            setup: None,
            config_path: active_agent_config_path(),
            explicit_config: false,
            certificate_confirmation: None,
            status: UiStatus::Starting,
            agent_instance_id: None,
            relay: String::new(),
            transfer_root: None,
            capabilities: CapabilitySet::default(),
            pairing_code: None,
            pairing_code_expires_at: None,
            latest_update: None,
            active_connections: 0,
            controller_bindings: Vec::new(),
            operation_logs: VecDeque::new(),
            running_operations: BTreeSet::new(),
            last_operation_result: None,
            log_drawer_open: false,
            log_filter: LogFilter::All,
            log_unread: 0,
            permission_control: AgentPermissionControl::default(),
            control_ui: ControlUi::default(),
            ui_language,
            elevated: detect_elevated(),
            translator,
            appearance,
            language_file,
            show_stop_confirmation: false,
            show_advanced_settings: false,
            resource_settings: ResourceSettings::default(),
            transfer_root_open_error: None,
            allow_close: false,
            copied_until: None,
            layout_is_setup: None,
            window_centering: WindowCenteringState::default(),
            native_hwnd: native_window_hwnd(cc),
            applied_titlebar_dark: None,
            titlebar_sync_failures: (None, 0),
        };
        app.sync_window_caption_color(&cc.egui_ctx);
        match startup {
            StartupState::Ready {
                config,
                config_path,
                explicit_config,
                demo: startup_demo,
            } => {
                app.config_path = config_path;
                app.explicit_config = explicit_config;
                app.relay.clone_from(&config.relay);
                app.control_ui.config = Some(config.clone());
                app.permission_control = AgentPermissionControl::from_config(&config);
                if startup_demo {
                    app.worker = spawn_demo(
                        &app.event_sender,
                        config,
                        app.shutdown.subscribe(),
                        app.ui_language.clone(),
                    );
                } else {
                    app.begin_connect(config);
                }
            }
            StartupState::Setup(setup) => {
                app.relay.clone_from(&setup.relay);
                app.config_path.clone_from(&setup.config_path);
                app.explicit_config = setup.explicit_config;
                app.setup = Some(setup);
            }
        }
        app
    }

    /// 主题变化时同步 Windows 11 原生标题栏底色与文字色，Win10 自动回退为方案 A。
    fn sync_window_caption_color(&mut self, ctx: &egui::Context) {
        self.sync_window_caption_color_with(ctx, remoteops_native_host::apply_window_caption_color);
    }

    /// 仅在原生同步返回成功时写入缓存；窗口最小化时延后，连续失败达到上限后停止无效重试。
    fn sync_window_caption_color_with(
        &mut self,
        ctx: &egui::Context,
        apply: impl FnOnce(isize, [u8; 3], [u8; 3], bool) -> bool,
    ) {
        let Some(hwnd) = self.native_hwnd else {
            return;
        };
        let theme = ctx.theme();
        let dark = theme == egui::Theme::Dark;
        if self.applied_titlebar_dark == Some(dark) {
            // 切回已成功缓存的目标主题时清空先前其他主题的失败计数，确保往返切换后拥有完整重试预算。
            self.titlebar_sync_failures = (None, 0);
            return;
        }
        if ctx.input(|input| input.viewport().minimized.unwrap_or(false)) {
            return;
        }
        if self.titlebar_sync_failures.0 == Some(dark)
            && self.titlebar_sync_failures.1 >= MAX_TITLEBAR_SYNC_ATTEMPTS
        {
            return;
        }
        let colors = Palette::for_theme(theme);
        if apply(
            hwnd,
            [
                colors.background.r(),
                colors.background.g(),
                colors.background.b(),
            ],
            [colors.text.r(), colors.text.g(), colors.text.b()],
            dark,
        ) {
            self.applied_titlebar_dark = Some(dark);
            self.titlebar_sync_failures = (None, 0);
        } else {
            // DWM 局部失败可能已改动标题栏底色却未改文字色，不能再信任先前缓存的旧主题；
            // 置为 None 确保用户切回原主题时完整重刷所有标题栏属性。
            self.applied_titlebar_dark = None;
            if self.titlebar_sync_failures.0 == Some(dark) {
                self.titlebar_sync_failures.1 = self.titlebar_sync_failures.1.saturating_add(1);
            } else {
                self.titlebar_sync_failures = (Some(dark), 1);
            }
        }
    }

    /// 按当前信任配置启动 TLS 预检或直接启动 Agent。
    fn begin_connect(&mut self, config: AgentConfig) {
        self.relay.clone_from(&config.relay);
        self.clear_controller_state();
        self.status = UiStatus::Connecting;
        self.certificate_confirmation = None;
        if config.ca_cert.is_some() {
            self.start_live(config);
            return;
        }
        self.trust_worker =
            spawn_trust_bootstrap(&self.trust_sender, config, self.translator.language());
    }

    /// 启动真实 Agent 运行时。
    fn start_live(&mut self, config: AgentConfig) {
        self.control_ui.config = Some(config.clone());
        self.permission_control = AgentPermissionControl::from_config(&config);
        self.worker = spawn_live(
            &self.event_sender,
            config,
            self.shutdown.subscribe(),
            self.permission_control.clone(),
            self.profile.clone(),
            self.ui_language.clone(),
            self.test_key_fingerprint.clone(),
        );
    }

    /// 处理 TLS 预检线程返回的状态。
    fn receive_trust_events(&mut self) {
        if *self.shutdown.borrow() {
            return;
        }
        while let Ok(event) = self.trust_events.try_recv() {
            match event {
                TrustBootstrapEvent::Ready(config) => self.start_live(config),
                TrustBootstrapEvent::ConfirmationRequired {
                    config,
                    fingerprint,
                    reason,
                } => {
                    self.status = UiStatus::Failed(
                        self.translator.text("agent.certificate.confirm_required"),
                    );
                    self.certificate_confirmation = Some(CertificateConfirmation {
                        config,
                        fingerprint,
                        reason,
                        save_error: None,
                    });
                }
                TrustBootstrapEvent::Failed(message) => {
                    self.diagnostics.record("trust_bootstrap_failed");
                    self.diagnostics.record_detail("network_error", &message);
                    self.status = UiStatus::Failed(message);
                }
            }
        }
    }

    /// 将后台事件归并到当前界面快照。
    fn receive_events(&mut self) -> bool {
        self.receive_trust_events();
        let mut processed = 0;
        for _ in 0..MAX_EVENTS_PER_FRAME {
            let Ok(event) = self.events.try_recv() else {
                break;
            };
            self.apply_event(event);
            processed += 1;
        }
        let dropped = self.events.dropped_log_lines();
        if dropped > self.reported_dropped {
            let count = dropped - self.reported_dropped;
            self.reported_dropped = dropped;
            let message = self
                .translator
                .text_with("agent.log.omitted", &[("count", &count.to_string())]);
            self.apply_event(AgentEvent::OperationLog(AgentOperationLog {
                repetition: None,
                request_id: None,
                occurred_at: Utc::now(),
                level: AgentLogLevel::Info,
                message,
            }));
        }
        processed == MAX_EVENTS_PER_FRAME
    }

    /// 应用单个 Agent 生命周期事件。
    #[allow(clippy::too_many_lines)] // One exhaustive lifecycle dispatcher keeps disconnect cleanup together.
    fn apply_event(&mut self, event: AgentEvent) {
        if let AgentEvent::ScopedOperation { epoch, event } = event {
            if self.event_epoch == Some(epoch) {
                self.apply_event(*event);
            }
            return;
        }
        self.activity.observe(&event);
        self.observe_extension_event(&event);
        match event {
            AgentEvent::ConnectionEpoch(epoch) => {
                self.event_epoch = Some(epoch);
            }
            AgentEvent::ScopedOperation { .. } => unreachable!(),
            AgentEvent::Started {
                agent_instance_id,
                relay,
                transfer_root,
                capabilities,
            } => {
                self.clear_controller_state();
                self.agent_instance_id = Some(agent_instance_id);
                self.relay = relay;
                self.transfer_root = Some(transfer_root);
                self.capabilities = capabilities;
                self.status = UiStatus::Connecting;
            }
            AgentEvent::Connecting => {
                self.clear_controller_state();
                self.latest_update = None;
                self.status = UiStatus::Connecting;
            }
            AgentEvent::Connected {
                pairing_code,
                lease_expires_at,
                latest_update,
            } => {
                self.pairing_code = Some(pairing_code);
                self.pairing_code_expires_at = Some(lease_expires_at);
                self.latest_update = latest_update;
                self.status = if self.active_connections > 0 {
                    UiStatus::Controlled
                } else {
                    UiStatus::Waiting
                };
            }
            AgentEvent::Registered { latest_update, .. } => {
                self.pairing_code = None;
                self.pairing_code_expires_at = None;
                self.latest_update = latest_update;
                self.status = UiStatus::Waiting;
            }
            AgentEvent::LeaseRenewed { lease_expires_at } => {
                self.pairing_code_expires_at = Some(lease_expires_at);
            }
            AgentEvent::ControllerCountChanged { active_connections } => {
                self.active_connections = active_connections;
                if active_connections == 0 {
                    self.controller_bindings.clear();
                    self.running_operations.clear();
                    self.last_operation_result = None;
                }
                if matches!(self.status, UiStatus::Waiting | UiStatus::Controlled) {
                    self.status = if active_connections > 0 {
                        UiStatus::Controlled
                    } else {
                        UiStatus::Waiting
                    };
                }
            }
            AgentEvent::ControllerBindingsChanged { bindings } => {
                self.controller_bindings = bindings;
            }
            AgentEvent::ControlStatePending(id) => {
                self.control_ui.last_request = Some(id);
                self.control_ui.pending = Some((id, Instant::now()));
                self.control_ui.error = None;
            }
            AgentEvent::ControlStateResult(result) => {
                if self.control_ui.last_request == Some(result.request_id) {
                    self.control_ui.pending = None;
                    self.control_ui.error = result.error;
                }
            }
            AgentEvent::OperationStateChanged { request_id, state } => {
                if matches!(self.status, UiStatus::Controlled) {
                    match state {
                        AgentOperationState::Running => {
                            self.running_operations.insert(request_id);
                        }
                        AgentOperationState::Succeeded
                        | AgentOperationState::Failed
                        | AgentOperationState::Cancelled
                        | AgentOperationState::Interrupted => {
                            self.running_operations.remove(&request_id);
                            self.last_operation_result = Some((state, Utc::now()));
                        }
                    }
                }
            }
            // 新原生观察宿主使用结构化上下文；旧版日志保持既有呈现。
            AgentEvent::OperationContext { .. }
            | AgentEvent::OperationPresentation { .. }
            | AgentEvent::OperationOutputUpdate { .. } => {}
            AgentEvent::OperationLog(log) => {
                if let Some(diagnostic) = log.message.strip_prefix("图形探测：") {
                    self.diagnostics.record_detail("visual_probe", diagnostic);
                }
                store_operation_log(
                    &mut self.operation_logs,
                    log,
                    self.log_drawer_open,
                    &mut self.log_unread,
                );
            }
            AgentEvent::Reconnecting { message, .. } => {
                self.diagnostics.record("agent_reconnecting");
                self.diagnostics.record_detail("network_error", &message);
                self.clear_controller_state();
                self.status = UiStatus::Reconnecting(message);
            }
            AgentEvent::Stopped => {
                self.clear_controller_state();
                self.status = UiStatus::Stopped;
            }
            AgentEvent::Failed { message } => {
                self.clear_controller_state();
                self.diagnostics.record("agent_failed");
                self.diagnostics.record_detail("agent_error", &message);
                self.status = UiStatus::Failed(message);
            }
        }
    }

    /// 丢弃旧连接的控制状态，避免重连期间展示过期权限。
    fn clear_controller_state(&mut self) {
        self.event_epoch = None;
        self.activity.disconnect();
        if let Some(extension) = self.options.extension.as_mut() {
            extension.observe(&GuiEvent::Reset);
        }
        self.active_connections = 0;
        self.controller_bindings.clear();
        self.running_operations.clear();
        self.last_operation_result = None;
        self.control_ui.pending = None;
        self.control_ui.last_request = None;
        self.control_ui.error = None;
        self.control_ui.confirm_local = false;
    }

    /// 仅显示当前 AI 绑定明确上报的控制模式。
    fn controller_control_mode_label(&self) -> Option<String> {
        if !matches!(self.status, UiStatus::Controlled) {
            return None;
        }
        let binding = self
            .controller_bindings
            .iter()
            .find(|binding| binding.controller_kind == ControllerKind::Ai)?;
        if self.control_ui.pending.is_some() {
            return Some(self.translator.text("control.syncing"));
        }
        if self.control_ui.error.is_some() {
            return Some(self.translator.text("control.failed"));
        }
        let key = match binding.control_state.as_ref().map(|state| state.mode) {
            Some(ControllerControlMode::StepByStep) => "status.step_by_step",
            Some(ControllerControlMode::FullAccess) => "status.full_access_authorized",
            Some(ControllerControlMode::Expired) => "status.full_access_expired",
            Some(ControllerControlMode::ReadOnly) => "status.read_only",
            Some(ControllerControlMode::ExternalApproval) => "status.approval",
            None => "status.control_mode_unsynced",
        };
        let mut label = self.translator.text(key);
        if let Some(state) = &binding.control_state
            && state.mode == ControllerControlMode::FullAccess
        {
            let source = match state.source {
                Some(ControlSource::Local) => "control.source.local",
                Some(ControlSource::LocalDefault) => "control.source.default",
                _ => "control.source.mcp",
            };
            label.push_str(" · ");
            label.push_str(&self.translator.text(source));
        }
        Some(label)
    }

    /// 请求后台清理资源，实际线程结束后再关闭进程。
    fn stop_and_close(&mut self, ctx: &egui::Context) {
        self.shutdown.send_replace(true);
        self.clear_controller_state();
        self.status = UiStatus::Stopped;
        self.show_stop_confirmation = false;
        self.finish_shutdown_if_ready(ctx);
    }

    /// 停止通知可能被订阅丢弃，因此以后台线程实际退出为准。
    fn finish_shutdown_if_ready(&mut self, ctx: &egui::Context) -> bool {
        if !*self.shutdown.borrow() {
            return false;
        }
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            ctx.request_repaint_after(Duration::from_millis(100));
            return false;
        }
        self.allow_close = true;
        self.status = UiStatus::Stopped;
        ctx.send_viewport_cmd(ViewportCommand::Close);
        true
    }

    /// 资源清理期间保持明确的双语退出状态。
    fn shutdown_label(&self) -> Option<String> {
        (*self.shutdown.borrow() && !self.allow_close)
            .then(|| self.translator.text("agent.shutdown.cleaning"))
    }

    /// 切换界面语言，并重新应用可选外部语言包。
    fn set_language(&mut self, language: Language, ctx: &egui::Context) {
        self.translator.set_language(language);
        self.ui_language.set(target_ui_language(language));
        if let Some(path) = &self.language_file {
            let _ = self.translator.overlay_file(path);
        }
        apply_product_texts(&mut self.translator, &self.profile, &self.options);
        ctx.send_viewport_cmd(ViewportCommand::Title(agent_window_title(
            &self.translator,
            &self.profile,
        )));
    }

    /// 保存首次配置并开始 TLS 预检。
    fn save_setup_and_connect(&mut self) {
        let Some(setup) = self.setup.as_ref() else {
            return;
        };
        let config = match setup.build_config().and_then(|config| {
            config.resolve_product(
                &self.profile,
                Some((&setup.base_config.relay, &setup.base_config.server_name)),
            )
        }) {
            Ok(config) => config,
            Err(error) => {
                if let Some(setup) = self.setup.as_mut() {
                    setup.error = Some(error.to_string());
                }
                return;
            }
        };
        let save_result = save_config_for_product(
            &config,
            &self.profile,
            &setup.config_path,
            setup.explicit_config,
            &self.translator,
        );
        match save_result {
            Ok(path) => {
                self.config_path = path;
                self.explicit_config = setup.explicit_config;
                self.setup = None;
                self.begin_connect(config);
            }
            Err(error) => {
                if let Some(setup) = self.setup.as_mut() {
                    setup.error = Some(error.to_string());
                }
            }
        }
    }

    /// 渲染首次运行配置页面。
    #[allow(clippy::too_many_lines)]
    fn render_setup(&mut self, ui: &mut egui::Ui) {
        let colors = Palette::current(ui.ctx());
        let mut save_clicked = false;
        Frame::new()
            .fill(colors.background)
            .inner_margin(Margin::symmetric(28, 24))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui_kit::icon_tile(ui, colors, Tone::Accent, icons::GEAR, 34.0, 18.0);
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(self.translator.text("agent.setup.title"))
                            .font(ui_kit::semibold_font(17.0))
                            .color(colors.text),
                    );
                    let language_width = ui.available_width();
                    ui.allocate_ui_with_layout(
                        Vec2::new(language_width, 32.0),
                        Layout::right_to_left(Align::Center),
                        |ui| {
                            for language in [Language::EnUs, Language::ZhCn] {
                                let selected = self.translator.language() == language;
                                if ui
                                    .selectable_label(
                                        selected,
                                        RichText::new(
                                            self.translator
                                                .text(&format!("language.{}", language.code())),
                                        )
                                        .font(ui_kit::body_font(13.0)),
                                    )
                                    .clicked()
                                {
                                    self.set_language(language, ui.ctx());
                                }
                            }
                        },
                    );
                });
                ui.add_space(18.0);
                let Some(setup) = self.setup.as_mut() else {
                    return;
                };
                ui_kit::card_frame(colors)
                    .inner_margin(Margin::symmetric(18, 16))
                    .show(ui, |ui| {
                        Grid::new("agent-first-run-setup")
                            .num_columns(2)
                            .spacing(Vec2::new(16.0, 12.0))
                            .min_col_width(136.0)
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(self.translator.text("agent.setup.relay"))
                                        .font(ui_kit::semibold_font(13.0))
                                        .color(colors.text),
                                );
                                ui.add_enabled(
                                    !self.profile.endpoint.is_fixed(),
                                    egui::TextEdit::singleline(&mut setup.relay)
                                        .desired_width(f32::INFINITY)
                                        .min_size(Vec2::new(0.0, 34.0))
                                        .margin(Margin::symmetric(10, 7))
                                        .hint_text("relay.example.com:7443"),
                                );
                                ui.end_row();
                            });
                        ui.add_space(12.0);
                        ui.label(
                            RichText::new(self.translator.text_with(
                                "agent.setup.config_path",
                                &[("path", &setup.config_path.display().to_string())],
                            ))
                            .font(ui_kit::body_font(12.0))
                            .color(colors.secondary),
                        );
                        if let Some(error) = &setup.error {
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(setup_error_message(error, &self.translator))
                                    .font(ui_kit::body_font(12.0))
                                    .color(colors.danger_text),
                            );
                        }
                    });
                ui.add_space(18.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    save_clicked = ui
                        .add(
                            egui::Button::new(
                                RichText::new(self.translator.text("agent.setup.save_connect"))
                                    .font(ui_kit::semibold_font(13.0))
                                    .color(Color32::WHITE),
                            )
                            .fill(colors.accent)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(8))
                            .min_size(Vec2::new(152.0, 36.0)),
                        )
                        .clicked();
                });
            });
        if save_clicked {
            self.save_setup_and_connect();
        }
    }

    /// 渲染未知或变化证书的本地确认窗口。
    fn render_certificate_confirmation(&mut self, ctx: &egui::Context) {
        let colors = Palette::current(ctx);
        let Some(confirmation) = self.certificate_confirmation.as_ref() else {
            return;
        };
        let mut action = None;
        egui::Window::new(self.translator.text("agent.certificate.title"))
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .default_width(452.0)
            .max_width(460.0)
            .max_height(335.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("agent-certificate-confirmation-scroll")
                    .max_height(210.0)
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(self.translator.text("agent.certificate.warning"))
                                    .color(colors.danger)
                                    .strong(),
                            )
                            .wrap(),
                        );
                        ui.add_space(8.0);
                        ui.add(
                            egui::Label::new(self.translator.text_with(
                                "agent.certificate.relay",
                                &[("relay", &confirmation.config.relay)],
                            ))
                            .wrap(),
                        );
                        ui.label(self.translator.text("agent.certificate.fingerprint"));
                        ui.add(
                            egui::Label::new(RichText::new(&confirmation.fingerprint).monospace())
                                .wrap(),
                        );
                        ui.add_space(6.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(&confirmation.reason)
                                    .color(colors.secondary)
                                    .size(12.0),
                            )
                            .wrap(),
                        );
                        if let Some(error) = &confirmation.save_error {
                            ui.add_space(6.0);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(error).color(colors.danger).size(12.0),
                                )
                                .wrap(),
                            );
                        }
                    });
                ui.add_space(10.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .button(self.translator.text("agent.certificate.cancel"))
                        .clicked()
                    {
                        action = Some(CertificateAction::Cancel);
                    }
                    if ui
                        .button(self.translator.text("agent.certificate.continue_once"))
                        .clicked()
                    {
                        action = Some(CertificateAction::ContinueOnce);
                    }
                    if ui
                        .button(self.translator.text("agent.certificate.trust_save"))
                        .clicked()
                    {
                        action = Some(CertificateAction::TrustAndSave);
                    }
                });
            });
        if let Some(action) = action {
            self.apply_certificate_action(action);
        }
    }

    /// 应用本地用户对未知证书的决定。
    fn apply_certificate_action(&mut self, action: CertificateAction) {
        let Some(mut confirmation) = self.certificate_confirmation.take() else {
            return;
        };
        match action {
            CertificateAction::Cancel => {
                self.status = UiStatus::Failed(self.translator.text("agent.certificate.cancelled"));
            }
            CertificateAction::ContinueOnce => {
                confirmation.config.tls_fingerprint = Some(confirmation.fingerprint.clone());
                self.begin_connect(confirmation.config);
            }
            CertificateAction::TrustAndSave => {
                confirmation.config.tls_fingerprint = Some(confirmation.fingerprint.clone());
                match save_config_for_product(
                    &confirmation.config,
                    &self.profile,
                    &self.config_path,
                    self.explicit_config,
                    &self.translator,
                ) {
                    Ok(path) => {
                        self.config_path = path;
                        self.begin_connect(confirmation.config);
                    }
                    Err(error) => {
                        confirmation.save_error = Some(error.to_string());
                        self.certificate_confirmation = Some(confirmation);
                    }
                }
            }
        }
    }

    /// 渲染当前控制码区：待机态展示白底大卡片，进行中态收成可复制小横条。
    fn render_status_card(&mut self, ui: &mut egui::Ui) {
        if matches!(self.status, UiStatus::Controlled) {
            self.render_pairing_code_strip(ui);
            return;
        }
        let colors = Palette::current(ui.ctx());
        let compact = self.options.layout == GuiLayout::Compact;
        // 卡片外框画在默认渲染函数内部，避免扩展区替换时出现双重边框。
        ui_kit::card_frame(colors)
            .inner_margin(Margin::symmetric(18, if compact { 12 } else { 15 }))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.set_min_height(22.0);
                    ui.label(
                        RichText::new(self.translator.text("agent.pairing_code"))
                            .font(ui_kit::body_font(12.0))
                            .color(colors.secondary),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui_kit::pill(
                            ui,
                            colors,
                            Tone::Neutral,
                            Some(icons::CLOCK),
                            &self.pairing_code_expiry_label(),
                            12.0,
                        );
                    });
                });
                ui.add_space(if compact { 8.0 } else { 12.0 });
                self.render_pairing_code_row(ui);
                if let Some(detail) = self.status.detail() {
                    ui.add_space(6.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(detail)
                                .font(ui_kit::body_font(12.0))
                                .color(colors.danger_text),
                        )
                        .truncate(),
                    )
                    .on_hover_text(detail);
                }
            });
    }

    /// 返回当前控制码的租约倒计时文案。
    fn pairing_code_expiry_label(&self) -> String {
        if self.pairing_code.is_none() {
            return self.translator.text("agent.pairing_code.loading");
        }
        let Some(expires_at) = self.pairing_code_expires_at.as_ref() else {
            return self.translator.text("status.pairing_code_ephemeral");
        };
        let Some(seconds) = pairing_code_remaining_seconds(expires_at, &Utc::now()) else {
            return self.translator.text("agent.pairing_code.expired");
        };
        self.translator.text_with(
            "agent.pairing_code.expires_in",
            &[("time", &format_countdown(seconds))],
        )
    }

    /// 判断当前控制码是否仍可复制。
    fn pairing_code_is_active(&self) -> bool {
        self.pairing_code.is_some()
            && self
                .pairing_code_expires_at
                .as_ref()
                .is_none_or(|expires_at| {
                    pairing_code_remaining_seconds(expires_at, &Utc::now()).is_some()
                })
    }

    /// 渲染低频三点渐亮加载指示器，保持连接/重连期间 500ms 刷新节拍。
    #[allow(clippy::cast_possible_truncation)]
    fn render_loading_dots(&self, ui: &mut egui::Ui, compact: bool) {
        let colors = Palette::current(ui.ctx());
        let width = if compact { 36.0 } else { 54.0 };
        let height = if compact { 18.0 } else { 24.0 };
        let step = if compact { 12.0 } else { 18.0 };
        let radius = if compact { 2.5 } else { 3.5 };
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), egui::Sense::hover());
        let loading = !matches!(self.status, UiStatus::Failed(_) | UiStatus::Stopped);
        let time = ui.input(|input| input.time) as f32;
        for index in [0.0_f32, 1.0, 2.0] {
            let phase = time * std::f32::consts::TAU / 1.8 - index * 0.7;
            let opacity = if loading {
                0.35 + 0.65 * (phase.sin() + 1.0) / 2.0
            } else {
                0.35
            };
            let center = egui::pos2(rect.left() + step * 0.5 + index * step, rect.center().y);
            ui.painter()
                .circle_filled(center, radius, colors.accent.gamma_multiply(opacity));
        }
        if loading
            && ui.is_rect_visible(rect)
            && !ui.input(|input| input.viewport().minimized.unwrap_or(false))
        {
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        }
    }

    /// 渲染待机卡片内的 40px 等宽粗体控制码与浅蓝复制按钮。
    fn render_pairing_code_row(&mut self, ui: &mut egui::Ui) {
        let colors = Palette::current(ui.ctx());
        let compact = self.options.layout == GuiLayout::Compact;
        let row_height = if compact { 44.0 } else { 52.0 };
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), row_height),
            Layout::left_to_right(Align::Center),
            |ui| {
                let Some(pairing_code) = self.pairing_code.as_deref() else {
                    ui.add_space(centered_left_padding(ui.available_width(), 54.0));
                    self.render_loading_dots(ui, false);
                    return;
                };
                let code = display_pairing_code(pairing_code);
                let code_active = self.pairing_code_is_active();
                let code_color = if code_active {
                    colors.text
                } else {
                    colors.secondary
                };
                let code_size = if compact { 34.0 } else { 40.0 };
                let job =
                    ui_kit::grouped_code_layout_job(&code, code_size, code_color, colors.tertiary);
                ui.add(egui::Label::new(job).selectable(false));

                let copied = self
                    .copied_until
                    .is_some_and(|deadline| deadline > Instant::now());
                let (icon, label_key) = if copied {
                    (icons::CHECK, "agent.action.copied")
                } else {
                    (icons::COPY, "agent.action.copy")
                };
                let label = self.translator.text(label_key);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let response = ui
                        .add_enabled_ui(code_active, |ui| {
                            ui_kit::soft_button(ui, colors, Some(icon), &label, 36.0)
                        })
                        .inner
                        .on_hover_text(&label);
                    if response.clicked()
                        && let Some(pairing_code) = &self.pairing_code
                    {
                        ui.ctx().copy_text(pairing_code.clone());
                        self.copied_until = Some(Instant::now() + Duration::from_secs(3));
                    }
                });
            },
        );
    }

    /// 渲染进行中态的紧凑控制码横条，保留一键复制与倒计时显示。
    fn render_pairing_code_strip(&mut self, ui: &mut egui::Ui) {
        let colors = Palette::current(ui.ctx());
        ui_kit::strip_frame(colors).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().interact_size.y = 24.0;
            ui.horizontal(|ui| {
                ui.set_min_height(24.0);
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(
                    RichText::new(self.translator.text("agent.pairing_code"))
                        .font(ui_kit::body_font(12.0))
                        .color(colors.secondary),
                );
                if let Some(pairing_code) = self.pairing_code.as_deref() {
                    let code = display_pairing_code(pairing_code);
                    let code_active = self.pairing_code_is_active();
                    let code_color = if code_active {
                        colors.text
                    } else {
                        colors.secondary
                    };
                    let job =
                        ui_kit::grouped_code_layout_job(&code, 15.0, code_color, colors.tertiary);
                    ui.add(egui::Label::new(job).selectable(false));
                    let copied = self
                        .copied_until
                        .is_some_and(|deadline| deadline > Instant::now());
                    let (icon, tooltip_key) = if copied {
                        (icons::CHECK, "agent.action.copied")
                    } else {
                        (icons::COPY, "agent.action.copy")
                    };
                    let response = ui
                        .add_enabled_ui(code_active, |ui| {
                            ui_kit::ghost_button(
                                ui,
                                colors,
                                "strip-copy-code",
                                Some(icon),
                                None,
                                None,
                                24.0,
                            )
                        })
                        .inner
                        .on_hover_text(self.translator.text(tooltip_key));
                    if response.clicked()
                        && let Some(pairing_code) = &self.pairing_code
                    {
                        ui.ctx().copy_text(pairing_code.clone());
                        self.copied_until = Some(Instant::now() + Duration::from_secs(3));
                    }
                } else {
                    self.render_loading_dots(ui, true);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let expiry = self.pairing_code_expiry_label();
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("{} {expiry}", icons::CLOCK))
                                .font(ui_kit::body_font(12.0))
                                .color(colors.secondary),
                        )
                        .truncate()
                        .selectable(false),
                    )
                    .on_hover_text(expiry);
                });
            });
        });
    }

    /// 渲染进行中态的权限摘要卡片，点击仍打开原有“控制权限”弹窗。
    fn render_permission_card(&mut self, ui: &mut egui::Ui) {
        let Some(mode_label) = self.controller_control_mode_label() else {
            return;
        };
        let colors = Palette::current(ui.ctx());
        let compact = self.options.layout == GuiLayout::Compact;
        let (tone, pill_icon) = self.permission_visual_tone();
        let (_, icon_fg, _) = tone.colors(colors);
        let response = ui_kit::card_row(
            ui,
            colors,
            "session-permission-card",
            Margin::symmetric(12, if compact { 7 } else { 9 }),
            |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            ui.add(
                                egui::Label::new(
                                    RichText::new(icons::SHIELD_CHECK)
                                        .font(ui_kit::body_font(13.0))
                                        .color(icon_fg),
                                )
                                .selectable(false),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(self.translator.text("control.title"))
                                        .font(ui_kit::body_font(12.0))
                                        .color(colors.secondary),
                                )
                                .selectable(false),
                            );
                        });
                        // 控制模式文案维持 14px 整数字号，确保中英文均清晰可读且通过布局契约测试。
                        ui_kit::pill(ui, colors, tone, Some(pill_icon), &mode_label, 14.0);
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(icons::CARET_RIGHT)
                                    .font(ui_kit::body_font(15.0))
                                    .color(colors.tertiary),
                            )
                            .selectable(false),
                        );
                    });
                });
            },
        )
        .on_hover_text(self.translator.text("control.title"));
        if response.clicked() {
            self.control_ui.open = true;
        }
    }

    /// 返回当前权限状态对应的语义色调与徽章图标。
    fn permission_visual_tone(&self) -> (Tone, &'static str) {
        if self.control_ui.error.is_some() {
            return (Tone::Danger, icons::WARNING);
        }
        if self.control_ui.pending.is_some() {
            return (Tone::Accent, icons::SPINNER_GAP);
        }
        match self.current_control_state().map(|state| state.mode) {
            Some(ControllerControlMode::FullAccess) => (Tone::Warning, icons::LIGHTNING),
            Some(ControllerControlMode::StepByStep | ControllerControlMode::Expired) => {
                (Tone::Accent, icons::LIST_CHECKS)
            }
            Some(ControllerControlMode::ReadOnly | ControllerControlMode::ExternalApproval)
            | None => (Tone::Neutral, icons::SHIELD_CHECK),
        }
    }

    /// 返回当前已绑定控制端的简短状态。
    fn controller_status_label(&self) -> String {
        match self.active_connections {
            0 => self.translator.text("agent.engineer.waiting"),
            _ => self.translator.text("agent.engineer.connected"),
        }
    }

    fn connection_heading(&self) -> String {
        if let Some(label) = self.shutdown_label() {
            return label;
        }
        let key = match self.status {
            UiStatus::Starting => "status.starting",
            UiStatus::Connecting => "status.connecting",
            UiStatus::Reconnecting(_) => "status.reconnecting",
            UiStatus::Failed(_) => "status.failed",
            UiStatus::Stopped => "status.stopped",
            _ => return self.controller_status_label(),
        };
        self.translator.text(key)
    }

    /// 返回当前操作状态摘要；连接不可用时优先显示生命周期状态。
    fn operation_status_label(&self) -> String {
        if let Some(label) = self.shutdown_label() {
            return label;
        }
        let key = match self.status {
            UiStatus::Starting => "status.starting",
            UiStatus::Connecting => "status.connecting",
            UiStatus::Waiting => "agent.engineer.waiting",
            UiStatus::Reconnecting(_) => "status.reconnecting",
            UiStatus::Stopped => "status.stopped",
            UiStatus::Failed(_) => "status.failed",
            UiStatus::Controlled if !self.running_operations.is_empty() => {
                return self.translator.text_with(
                    "agent.operation.running",
                    &[("count", &self.running_operations.len().to_string())],
                );
            }
            UiStatus::Controlled
                if matches!(
                    self.last_operation_result,
                    Some((AgentOperationState::Failed, _))
                ) =>
            {
                "agent.operation.failed"
            }
            UiStatus::Controlled => "agent.operation.idle",
        };
        self.translator.text(key)
    }

    /// 返回最近结果的简短文案，完整输出保留在实时日志页。
    fn operation_result_label(&self) -> String {
        self.last_operation_result.map_or_else(
            || self.translator.text("agent.operation.log_hint"),
            |(state, time)| {
                let key = match state {
                    AgentOperationState::Cancelled => "agent.operation.result_cancelled",
                    AgentOperationState::Interrupted => "agent.operation.result_interrupted",
                    AgentOperationState::Failed => "agent.operation.result_failed",
                    _ => "agent.operation.result_succeeded",
                };
                format!(
                    "{} · {}",
                    time.with_timezone(&Local).format("%H:%M:%S"),
                    self.translator.text(key),
                )
            },
        )
    }

    /// 待机态下渲染“查看实时日志”列表行，避免与页眉重复展示“等待工程师连接”。
    fn render_idle_logs_row(&mut self, ui: &mut egui::Ui, colors: Palette, tooltip: &str) {
        let response = ui_kit::card_row(
            ui,
            colors,
            "idle-logs-row",
            Margin::symmetric(14, 10),
            |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    ui_kit::icon_tile(ui, colors, Tone::Neutral, icons::FILE_TEXT, 34.0, 17.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(tooltip)
                                .font(ui_kit::body_font(13.0))
                                .color(colors.secondary),
                        )
                        .truncate()
                        .selectable(false),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(icons::CARET_RIGHT)
                                    .font(ui_kit::body_font(15.0))
                                    .color(colors.tertiary),
                            )
                            .selectable(false),
                        );
                    });
                });
            },
        )
        .on_hover_text(tooltip);
        if response.clicked() {
            self.log_drawer_open = true;
            self.log_unread = 0;
        }
    }

    /// 渲染操作状态卡片：待机展示“查看实时日志”列表行，进行中展示状态、结果与进度轨道。
    fn render_operation_status(&mut self, ui: &mut egui::Ui) {
        let colors = Palette::current(ui.ctx());
        let tooltip = self.translator.text("agent.operation.log_hint");
        if !matches!(self.status, UiStatus::Controlled) && self.shutdown_label().is_none() {
            self.render_idle_logs_row(ui, colors, &tooltip);
            return;
        }

        let running = !self.running_operations.is_empty();
        let failed = matches!(self.status, UiStatus::Failed(_))
            || (matches!(self.status, UiStatus::Controlled)
                && !running
                && matches!(
                    self.last_operation_result,
                    Some((AgentOperationState::Failed, _))
                ));
        let (dot_core, dot_halo) = if failed {
            (colors.danger, colors.danger_surface)
        } else {
            (colors.accent, colors.accent_soft)
        };
        let result_icon = self.last_operation_result.map(|(state, _)| match state {
            AgentOperationState::Succeeded => (icons::CHECK_CIRCLE, colors.success),
            AgentOperationState::Failed => (icons::X_CIRCLE, colors.danger_text),
            AgentOperationState::Cancelled | AgentOperationState::Interrupted => {
                (icons::WARNING, colors.warning_text)
            }
            AgentOperationState::Running => (icons::ARROW_CLOCKWISE, colors.accent),
        });
        let status_label = self.operation_status_label();
        let result_label = self.operation_result_label();
        let response = ui_kit::card_row(
            ui,
            colors,
            "session-operation-status",
            Margin::symmetric(10, 10),
            |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    ui_kit::status_dot(ui, dot_core, dot_halo, 8.0, 2.0, false);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&status_label)
                                .font(ui_kit::semibold_font(14.0))
                                .color(colors.text),
                        )
                        .truncate()
                        .halign(Align::Min)
                        .selectable(false),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(icons::CARET_RIGHT)
                                    .font(ui_kit::body_font(15.0))
                                    .color(colors.tertiary),
                            )
                            .selectable(false),
                        );
                    });
                });
                ui.horizontal(|ui| {
                    ui.add_space(16.0);
                    ui.spacing_mut().item_spacing.x = 5.0;
                    if let Some((icon, color)) = result_icon {
                        ui.add(
                            egui::Label::new(
                                RichText::new(icon)
                                    .font(ui_kit::body_font(12.0))
                                    .color(color),
                            )
                            .selectable(false),
                        );
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(&result_label)
                                .font(ui_kit::body_font(12.0))
                                .color(colors.secondary),
                        )
                        .truncate()
                        .halign(Align::Min)
                        .selectable(false),
                    );
                });
                ui.add_space(4.0);
                ui_kit::progress_track(ui, colors, running);
            },
        )
        .on_hover_text(tooltip);
        if response.clicked() {
            self.log_drawer_open = true;
            self.log_unread = 0;
        }
    }

    /// 在连接详情中展示能力可用性。
    fn render_capabilities(&mut self, ui: &mut egui::Ui) {
        let colors = Palette::current(ui.ctx());
        let capabilities = [
            (
                icons::TERMINAL_WINDOW,
                "agent.capability.command_short",
                self.has_shell_capability(),
            ),
            (
                icons::FILE,
                "agent.capability.file_short",
                self.capabilities.contains(Capability::FileTransfer),
            ),
            (
                icons::HARD_DRIVES,
                "agent.capability.ssh_short",
                self.capabilities.contains(Capability::Ssh),
            ),
            (
                icons::PLUG,
                "agent.capability.serial_short",
                self.capabilities.contains(Capability::Serial),
            ),
        ];
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
            for (icon, key, enabled) in capabilities {
                let tone = if enabled {
                    Tone::Success
                } else {
                    Tone::Neutral
                };
                ui.add_enabled_ui(enabled, |ui| {
                    ui_kit::pill(
                        ui,
                        colors,
                        tone,
                        Some(icon),
                        &self.translator.text(key),
                        12.0,
                    )
                })
                .inner
                .on_hover_text(self.translator.text(if enabled {
                    "agent.capability.enabled"
                } else {
                    "agent.capability.disabled"
                }));
            }
        });
    }

    /// 日志使用完整页面，避免窄抽屉遮挡主界面。
    #[allow(clippy::too_many_lines)]
    fn render_log_page(&mut self, ui: &mut egui::Ui) {
        let colors = Palette::current(ui.ctx());
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(colors.background)
                    .inner_margin(Margin::symmetric(18, 16)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.label(
                        RichText::new(icons::LIST_BULLETS)
                            .font(ui_kit::body_font(18.0))
                            .color(colors.accent),
                    );
                    ui.label(
                        RichText::new(self.translator.text("agent.log.title"))
                            .font(ui_kit::semibold_font(17.0))
                            .color(colors.text),
                    );
                    ui_kit::pill(
                        ui,
                        colors,
                        Tone::Neutral,
                        None,
                        &self.translator.text_with(
                            "agent.log.count",
                            &[("count", &self.operation_logs.len().to_string())],
                        ),
                        11.0,
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui_kit::outline_button(
                            ui,
                            colors,
                            Some(icons::ARROW_LEFT),
                            &self.translator.text("agent.log.back"),
                            Vec2::new(72.0, 30.0),
                        )
                        .clicked()
                        {
                            self.log_drawer_open = false;
                        }
                    });
                });
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let clear_label = self.translator.text("agent.log.clear");
                    let filter_width = (ui.available_width() - 78.0).max(240.0);
                    ui.allocate_ui(Vec2::new(filter_width, 34.0), |ui| {
                        let filters = [
                            (LogFilter::All, self.translator.text("agent.log.filter_all")),
                            (
                                LogFilter::Running,
                                self.translator.text("agent.log.filter_running"),
                            ),
                            (
                                LogFilter::Success,
                                self.translator.text("agent.log.filter_success"),
                            ),
                            (
                                LogFilter::Error,
                                self.translator.text("agent.log.filter_error"),
                            ),
                            (
                                LogFilter::Info,
                                self.translator.text("agent.log.filter_info"),
                            ),
                        ];
                        ui_kit::segmented(
                            ui,
                            colors,
                            "log-filter-segmented",
                            &filters,
                            &mut self.log_filter,
                            12.0,
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui_kit::ghost_button(
                            ui,
                            colors,
                            "log-clear-btn",
                            Some(icons::TRASH),
                            Some(&clear_label),
                            None,
                            30.0,
                        )
                        .clicked()
                        {
                            self.operation_logs.clear();
                            self.log_unread = 0;
                        }
                    });
                });
                ui.add_space(10.0);
                ui_kit::card_frame(colors)
                    .inner_margin(Margin::symmetric(12, 10))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        egui::ScrollArea::vertical()
                            .id_salt("agent-operation-logs")
                            .auto_shrink([false, false])
                            .max_height((ui.available_height() - 4.0).max(80.0))
                            .show(ui, |ui| {
                                let filtered: Vec<_> = self
                                    .operation_logs
                                    .iter()
                                    .filter(|log| self.log_filter.matches(log.level))
                                    .collect();
                                if filtered.is_empty() {
                                    ui.vertical_centered(|ui| {
                                        let key = if self.operation_logs.is_empty() {
                                            "agent.log.empty"
                                        } else {
                                            "agent.log.filter_empty"
                                        };
                                        ui.add_space(28.0);
                                        ui.label(
                                            RichText::new(self.translator.text(key))
                                                .font(ui_kit::body_font(13.0))
                                                .color(colors.secondary),
                                        );
                                    });
                                    return;
                                }
                                ui.spacing_mut().item_spacing.y = 0.0;
                                for (index, log) in filtered.iter().enumerate() {
                                    let (icon, color) = match log.level {
                                        AgentLogLevel::Running => {
                                            (icons::ARROW_CLOCKWISE, colors.accent)
                                        }
                                        AgentLogLevel::Success => {
                                            (icons::CHECK_CIRCLE, colors.success)
                                        }
                                        AgentLogLevel::Error => {
                                            (icons::X_CIRCLE, colors.danger_text)
                                        }
                                        AgentLogLevel::Info => (icons::INFO, colors.secondary),
                                    };
                                    Frame::new()
                                        .fill(if index % 2 == 1 {
                                            colors.surface_inset
                                        } else {
                                            Color32::TRANSPARENT
                                        })
                                        .corner_radius(CornerRadius::same(7))
                                        .inner_margin(Margin::symmetric(8, 6))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui.horizontal_top(|ui| {
                                                ui.spacing_mut().item_spacing.x = 8.0;
                                                ui.label(
                                                    RichText::new(icon)
                                                        .font(ui_kit::body_font(14.0))
                                                        .color(color),
                                                );
                                                ui.vertical(|ui| {
                                                    ui.spacing_mut().item_spacing.y = 2.0;
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(log.message.clone())
                                                                .font(ui_kit::body_font(13.0))
                                                                .color(colors.text),
                                                        )
                                                        .selectable(true)
                                                        .wrap(),
                                                    );
                                                    let time = log
                                                        .occurred_at
                                                        .with_timezone(&Local)
                                                        .format("%H:%M:%S")
                                                        .to_string();
                                                    let metadata =
                                                        log.request_id.as_ref().map_or_else(
                                                            || time.clone(),
                                                            |id| {
                                                                format!(
                                                                    "{time} · {}",
                                                                    short_request_id(id)
                                                                )
                                                            },
                                                        );
                                                    ui.label(
                                                        RichText::new(metadata)
                                                            .font(ui_kit::code_font(11.0))
                                                            .color(colors.secondary),
                                                    );
                                                });
                                            });
                                        });
                                }
                            });
                    });
            });
    }

    /// 保存本地资源信任来源，不影响正在运行的连接。
    fn save_resource_settings(&mut self) -> anyhow::Result<()> {
        let mut config = self
            .control_ui
            .config
            .clone()
            .unwrap_or_else(|| AgentConfig::for_product(&self.profile));
        config.resource_tools.index_url = (!self.resource_settings.index_url.trim().is_empty())
            .then(|| self.resource_settings.index_url.trim().to_owned());
        config.resource_tools.allowed_origins = self
            .resource_settings
            .allowed_origins
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        config.resource_tools.validate()?;
        self.config_path = config.save_for_product(&self.profile, &self.config_path, false)?;
        if let Some(setup) = &mut self.setup {
            setup.base_config.resource_tools = config.resource_tools.clone();
        }
        self.control_ui.config = Some(config);
        Ok(())
    }

    /// 在现有设置入口编辑HTTPS来源；运行连接保持其启动时的信任快照。
    fn render_resource_settings(&mut self, ctx: &egui::Context) {
        if !self.resource_settings.open {
            return;
        }
        let mut save = false;
        let mut open = self.resource_settings.open;
        egui::Window::new(self.translator.text("agent.resources.title"))
            .id(egui::Id::new("resource-tool-settings"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(440.0)
            .max_width(452.0)
            .max_height(335.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("resource-tool-settings-scroll")
                    .max_height(245.0)
                    .show(ui, |ui| {
                        ui.label(self.translator.text("agent.resources.index_url"));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.resource_settings.index_url)
                                .desired_width(f32::INFINITY),
                        );
                        ui.weak("https://example.com/remoteops/v1/index.json");
                        ui.add_space(8.0);
                        ui.label(self.translator.text("agent.resources.allowed_origins"));
                        ui.add(
                            egui::TextEdit::multiline(&mut self.resource_settings.allowed_origins)
                                .desired_rows(4)
                                .desired_width(f32::INFINITY),
                        );
                        ui.weak(self.translator.text("agent.resources.allowed_origins_hint"));
                        ui.label(self.translator.text("agent.resources.trust_notice"));
                        if let Some(error) = &self.resource_settings.error {
                            ui.colored_label(Palette::current(ctx).danger, error);
                        }
                    });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    save = ui
                        .button(self.translator.text("agent.resources.save"))
                        .clicked();
                    if ui
                        .button(self.translator.text("agent.resources.cancel"))
                        .clicked()
                    {
                        self.resource_settings.open = false;
                    }
                });
            });
        self.resource_settings.open &= open;
        if save {
            match self.save_resource_settings() {
                Ok(()) => self.resource_settings.open = false,
                Err(error) => {
                    self.resource_settings.error =
                        Some(remoteops_agent::redact_diagnostic(&error.to_string()));
                }
            }
        }
    }

    /// 渲染只读运行信息；SSH 密码只在控制端 MCP 的本机安全窗口录入。
    #[allow(clippy::too_many_lines)]
    fn render_advanced_settings(&mut self, ctx: &egui::Context) {
        let colors = Palette::current(ctx);
        if !self.show_advanced_settings {
            return;
        }
        let modal = ui_kit::modal("agent-advanced-settings", colors);
        let response = modal.show(ctx, |ui| {
            ui.set_min_width(400.0);
            ui.set_max_width(416.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                ui_kit::icon_tile(ui, colors, Tone::Accent, icons::INFO, 34.0, 17.0);
                ui.label(
                    RichText::new(self.translator.text("agent.advanced.title"))
                        .font(ui_kit::semibold_font(16.0))
                        .color(colors.text),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui_kit::ghost_button(
                        ui,
                        colors,
                        "advanced-close-x",
                        Some(icons::X),
                        None,
                        None,
                        28.0,
                    )
                    .on_hover_text(self.translator.text("agent.advanced.close"))
                    .clicked()
                    {
                        self.show_advanced_settings = false;
                    }
                });
            });
            ui.add_space(12.0);
            Frame::new()
                .fill(colors.surface_inset)
                .stroke(Stroke::new(1.0, colors.border))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 8.0;
                    Self::render_detail_line(
                        ui,
                        icons::CLOUD,
                        &self.translator.text("agent.advanced.relay"),
                        self.relay.clone(),
                    );
                    Self::render_detail_line(
                        ui,
                        icons::SHIELD_CHECK,
                        &self.translator.text("agent.advanced.elevation"),
                        elevation_label(self.elevated, &self.translator),
                    );
                    let transfer_root = self.transfer_root.as_ref().map_or_else(
                        || self.translator.text("agent.advanced.not_initialized"),
                        |path| display_transfer_path(path),
                    );
                    if let Some(path) = self.transfer_root.clone() {
                        let clicked = Self::render_clickable_detail_line(
                            ui,
                            icons::FOLDER_OPEN,
                            &self.translator.text("agent.advanced.transfer_root"),
                            &transfer_root,
                            &self.translator.text("agent.advanced.open_transfer_root"),
                        );
                        if clicked {
                            self.transfer_root_open_error =
                                open_directory(&path).err().map(|error| {
                                    self.translator.text_with(
                                        "agent.advanced.open_transfer_root_failed",
                                        &[("error", &error.to_string())],
                                    )
                                });
                        }
                    } else {
                        Self::render_detail_line(
                            ui,
                            icons::FOLDER_OPEN,
                            &self.translator.text("agent.advanced.transfer_root"),
                            transfer_root,
                        );
                    }
                    if let Some(error) = &self.transfer_root_open_error {
                        ui.label(
                            RichText::new(error)
                                .font(ui_kit::body_font(12.0))
                                .color(colors.danger_text),
                        );
                    }
                });
            ui.add_space(12.0);
            ui.label(
                RichText::new(self.translator.text("agent.capability.title"))
                    .font(ui_kit::semibold_font(12.0))
                    .color(colors.secondary),
            );
            ui.add_space(6.0);
            self.render_capabilities(ui);
        });
        if response.should_close() {
            self.show_advanced_settings = false;
        }
    }

    /// 载入当前配置中的资源工具来源并打开编辑弹窗。
    fn open_resource_settings(&mut self) {
        let resource = self
            .control_ui
            .config
            .as_ref()
            .map(|config| &config.resource_tools);
        self.resource_settings.index_url = resource
            .and_then(|config| config.index_url.clone())
            .unwrap_or_default();
        self.resource_settings.allowed_origins =
            resource.map_or_else(String::new, |config| config.allowed_origins.join("\n"));
        self.resource_settings.error = None;
        self.resource_settings.open = true;
    }

    /// 渲染一行紧凑运行详情，长值通过悬停查看全文。
    fn render_detail_line(ui: &mut egui::Ui, icon: &str, label: &str, value: String) {
        let colors = Palette::current(ui.ctx());
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(icon)
                    .font(ui_kit::body_font(14.0))
                    .color(colors.secondary),
            );
            ui.label(
                RichText::new(format!("{label}:"))
                    .font(ui_kit::body_font(12.0))
                    .color(colors.secondary),
            );
            ui.add(
                egui::Label::new(
                    RichText::new(&value)
                        .font(ui_kit::body_font(12.0))
                        .color(colors.text),
                )
                .truncate(),
            )
            .on_hover_text(value);
        });
    }

    /// 渲染可点击的路径详情，保留右侧打开图标并截断过长路径。
    fn render_clickable_detail_line(
        ui: &mut egui::Ui,
        icon: &str,
        label: &str,
        value: &str,
        tooltip: &str,
    ) -> bool {
        let colors = Palette::current(ui.ctx());
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(icon)
                    .font(ui_kit::body_font(14.0))
                    .color(colors.secondary),
            );
            ui.label(
                RichText::new(format!("{label}:"))
                    .font(ui_kit::body_font(12.0))
                    .color(colors.secondary),
            );
            let available_width = ui.available_width();
            ui.allocate_ui_with_layout(
                Vec2::new(available_width, 18.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    let hint = format!("{tooltip}\n{value}");
                    let open = ui
                        .add(
                            egui::Label::new(
                                RichText::new(icons::ARROW_SQUARE_OUT)
                                    .font(ui_kit::body_font(14.0))
                                    .color(colors.accent_text),
                            )
                            .sense(egui::Sense::click()),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(&hint);
                    let path = ui
                        .add(
                            egui::Label::new(
                                RichText::new(value)
                                    .font(ui_kit::body_font(12.0))
                                    .color(colors.accent_text),
                            )
                            .truncate()
                            .sense(egui::Sense::click()),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(hint);
                    open.clicked() || path.clicked()
                },
            )
            .inner
        })
        .inner
    }

    /// 判断是否存在任一命令 Shell 能力。
    fn has_shell_capability(&self) -> bool {
        [
            Capability::Cmd,
            Capability::WindowsPowerShell,
            Capability::PowerShell,
        ]
        .into_iter()
        .any(|capability| self.capabilities.contains(capability))
    }

    /// 渲染 60px 底栏托盘内的次要入口与主停机按钮。
    fn render_action_bar(&mut self, ui: &mut egui::Ui) {
        let colors = Palette::current(ui.ctx());
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if ui_kit::ghost_button(
                ui,
                colors,
                "action-advanced-settings",
                Some(icons::INFO),
                Some(&self.translator.text("agent.action.advanced_settings")),
                None,
                34.0,
            )
            .clicked()
            {
                self.show_advanced_settings = true;
            }
            if ui_kit::ghost_button(
                ui,
                colors,
                "action-live-logs",
                Some(icons::FILE_TEXT),
                Some(&self.translator.text("agent.log.entry")),
                Some(self.log_unread),
                34.0,
            )
            .clicked()
            {
                self.log_drawer_open = true;
                self.log_unread = 0;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let clicked = if self.active_connections > 0 {
                    ui_kit::danger_button(
                        ui,
                        colors,
                        Some(icons::STOP_CIRCLE),
                        &self.translator.text("agent.action.stop_remote"),
                        Vec2::new(108.0, 34.0),
                    )
                    .clicked()
                } else {
                    ui_kit::outline_button(
                        ui,
                        colors,
                        Some(icons::SIGN_OUT),
                        &self.translator.text("agent.action.exit_agent"),
                        Vec2::new(104.0, 34.0),
                    )
                    .clicked()
                };
                if clicked {
                    self.show_stop_confirmation = true;
                }
            });
        });
    }

    /// 返回当前运行状态对应的页眉状态点颜色与待机呼吸标记。
    fn header_status_visual(&self, colors: Palette) -> (Color32, Color32, bool) {
        if self.shutdown_label().is_some() {
            return (colors.tertiary, colors.surface_inset, false);
        }
        match self.status {
            UiStatus::Waiting => (colors.accent, colors.accent_soft, true),
            UiStatus::Controlled => (colors.success, colors.success_soft, false),
            UiStatus::Connecting | UiStatus::Reconnecting(_) => {
                (colors.warning, colors.warning_soft, false)
            }
            UiStatus::Failed(_) => (colors.danger, colors.danger_surface, false),
            UiStatus::Starting | UiStatus::Stopped => {
                (colors.tertiary, colors.surface_inset, false)
            }
        }
    }

    /// 返回已连接控制端的类型胶囊列表（AI 与人工同时绑定时同时展示两者）。
    fn controller_kind_pills(&self) -> Vec<(Tone, &'static str, &'static str)> {
        if !matches!(self.status, UiStatus::Controlled) || self.shutdown_label().is_some() {
            return Vec::new();
        }
        let mut has_ai = false;
        let mut has_human = false;
        for binding in &self.controller_bindings {
            match binding.controller_kind {
                ControllerKind::Ai => has_ai = true,
                ControllerKind::Human => has_human = true,
            }
        }
        let mut pills = Vec::with_capacity(2);
        if has_ai {
            pills.push((Tone::Accent, icons::ROBOT, "agent.controller.ai"));
        }
        if has_human {
            pills.push((Tone::Neutral, icons::USER, "agent.controller.human"));
        }
        pills
    }

    // 方案 A 去重页眉：系统标题栏承接产品名与图标，客户区仅保留清爽单行状态与设置齿轮。
    fn render_header(&mut self, ui: &mut egui::Ui) {
        let colors = Palette::current(ui.ctx());
        let (dot_core, dot_halo, breathing) = self.header_status_visual(colors);
        let pills = self.controller_kind_pills();
        let hybrid_pills = pills.len() > 1;
        let spacing_x = if hybrid_pills { 6.0 } else { 8.0 };
        let pill_text_size = if hybrid_pills { 11.0 } else { 12.0 };
        let rendered_pills: Vec<(Tone, &'static str, String)> = pills
            .into_iter()
            .map(|(tone, icon, key)| (tone, icon, self.translator.text(key)))
            .collect();
        let heading = self.connection_heading();
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), 36.0),
            Layout::right_to_left(Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = spacing_x;
                self.render_preferences(ui);
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = spacing_x;
                    ui_kit::status_dot(ui, dot_core, dot_halo, 8.0, 3.0, breathing);
                    let pills_width: f32 = rendered_pills
                        .iter()
                        .map(|(tone, icon, text)| {
                            ui_kit::measure_pill_width(ui, *tone, Some(icon), text, pill_text_size)
                                + spacing_x
                        })
                        .sum();
                    let heading_natural_w = ui
                        .painter()
                        .layout_no_wrap(heading.clone(), ui_kit::semibold_font(17.0), colors.text)
                        .size()
                        .x;
                    let max_heading_w = (ui.available_width() - pills_width).max(40.0);
                    if heading_natural_w <= max_heading_w {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&heading)
                                    .font(ui_kit::semibold_font(17.0))
                                    .color(colors.text),
                            )
                            .selectable(false),
                        );
                    } else {
                        ui.allocate_ui_with_layout(
                            Vec2::new(max_heading_w, 36.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&heading)
                                            .font(ui_kit::semibold_font(17.0))
                                            .color(colors.text),
                                    )
                                    .truncate()
                                    .selectable(false),
                                )
                                .on_hover_text(&heading);
                            },
                        );
                    }
                    for (tone, icon, text) in &rendered_pills {
                        ui_kit::pill(ui, colors, *tone, Some(icon), text, pill_text_size);
                    }
                });
            },
        );
    }

    /// 主界面布局，返回内容边界以验证固定窗口下不会裁切。
    fn render_main(&mut self, ui: &mut egui::Ui) -> egui::Rect {
        const PAIRING_CODE_STRIP_RESERVED_HEIGHT: f32 = 44.0;

        apply_product_texts(&mut self.translator, &self.profile, &self.options);
        let colors = Palette::current(ui.ctx());
        let tray = egui::Panel::bottom("agent-action-tray")
            .exact_size(60.0)
            .show_separator_line(false)
            .frame(
                Frame::new()
                    .fill(colors.tray)
                    .inner_margin(Margin::symmetric(16, 12)),
            )
            .show(ui, |ui| {
                self.render_action_bar(ui);
            });
        // 底栏托盘顶部绘制 1px 柔和分割线，避免四边描边产生盒中盒观感。
        let tray_rect = tray.response.rect;
        ui.painter().hline(
            tray_rect.left()..=tray_rect.right(),
            tray_rect.top() + 0.5,
            Stroke::new(1.0, colors.border),
        );

        let compact = self.options.layout == GuiLayout::Compact;
        let controlled = matches!(self.status, UiStatus::Controlled);
        let gap = if compact { 10.0 } else { 14.0 };
        let central = egui::CentralPanel::default()
            .frame(Frame::new().fill(colors.background).inner_margin(Margin {
                left: 20,
                right: 20,
                top: if compact { 12 } else { 16 },
                bottom: 10,
            }))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                self.render_region(ExtensionSlot::Header, ui, |app, ui| {
                    app.render_header(ui);
                });
                ui.add_space(gap);
                if controlled {
                    let section_gap = if compact { 8.0 } else { 10.0 };
                    if self.controller_control_mode_label().is_some() {
                        self.render_permission_card(ui);
                        ui.add_space(section_gap);
                    }
                    // 先为下方紧凑控制码横条与间距预留高度，确保活动列表在剩余空间内滚动而不挤压控制码或底栏。
                    let max_activity_height =
                        (ui.available_height() - section_gap - PAIRING_CODE_STRIP_RESERVED_HEIGHT)
                            .max(72.0);
                    self.render_region(ExtensionSlot::Activity, ui, |app, ui| {
                        if app.options.activity {
                            app.activity.render_with_max_height(
                                ui,
                                app.translator.language(),
                                Some(max_activity_height),
                            );
                        } else {
                            app.render_operation_status(ui);
                        }
                    });
                    ui.add_space(section_gap);
                    self.render_region(ExtensionSlot::ConnectionHint, ui, |app, ui| {
                        app.render_status_card(ui);
                    });
                } else {
                    self.render_region(ExtensionSlot::ConnectionHint, ui, |app, ui| {
                        app.render_status_card(ui);
                    });
                    ui.add_space(gap);
                    let max_activity_height = ui.available_height().max(72.0);
                    self.render_region(ExtensionSlot::Activity, ui, |app, ui| {
                        if app.options.activity {
                            app.activity.render_with_max_height(
                                ui,
                                app.translator.language(),
                                Some(max_activity_height),
                            );
                        } else {
                            app.render_operation_status(ui);
                        }
                    });
                }
                ui.min_rect()
            });
        central.inner.union(tray_rect)
    }

    /// 语言和外观设置保持在右上角紧凑弹层内：严格锁宽、支持点外部/点 ×/按 Esc 立即关闭。
    fn render_preferences(&mut self, ui: &mut egui::Ui) {
        let colors = Palette::current(ui.ctx());
        let gear_button = egui::Button::new(
            RichText::new(icons::GEAR)
                .font(ui_kit::body_font(18.0))
                .color(colors.secondary),
        )
        .fill(Color32::TRANSPARENT)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(8))
        .min_size(Vec2::splat(32.0));
        let trigger = ui
            .add(gear_button)
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(self.translator.text("agent.preferences.title"));
        let popup_frame = Frame::new()
            .fill(colors.surface)
            .stroke(Stroke::new(1.0, colors.border_strong))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::symmetric(12, 9))
            .shadow(colors.modal_shadow());
        egui::Popup::from_toggle_button_response(&trigger)
            .align(egui::RectAlign::BOTTOM_END)
            .gap(4.0)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .frame(popup_frame)
            .width(256.0)
            .show(|ui| self.render_preferences_menu(ui, colors));
    }

    /// 在设置弹层内部绘制 1px 紧凑分割线，避免 egui 默认 separator 撑高弹层。
    fn render_preferences_divider(ui: &mut egui::Ui, colors: Palette) {
        let (rect, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 5.0), egui::Sense::hover());
        let y = rect.center().y;
        ui.painter().hline(
            rect.left()..=rect.right(),
            y,
            Stroke::new(1.0, colors.border),
        );
    }

    /// 渲染设置弹层底部单行版本/更新提示。
    fn render_preferences_footer(&self, ui: &mut egui::Ui, colors: Palette) {
        if let Some(latest) = &self.latest_update {
            ui.label(
                RichText::new(self.translator.text_with(
                    "agent.preferences.update_available",
                    &[
                        ("name", &self.profile.name),
                        ("version", &self.profile.version),
                        ("latest", latest),
                    ],
                ))
                .font(ui_kit::semibold_font(11.0))
                .color(colors.warning_text),
            );
        } else {
            ui.add(
                egui::Label::new(
                    RichText::new(format!(
                        "{} v{} · Core {}",
                        self.profile.name,
                        self.profile.version,
                        env!("CARGO_PKG_VERSION")
                    ))
                    .font(ui_kit::code_font(10.5))
                    .color(colors.tertiary),
                )
                .truncate(),
            );
        }
    }

    /// 渲染紧凑型设置弹层：严格锁宽防撑满窗口、提供显式关闭按钮，并用分段开关替代长列表。
    fn render_preferences_menu(&mut self, ui: &mut egui::Ui, colors: Palette) {
        ui.set_width(232.0);
        ui.set_max_width(232.0);
        ui.spacing_mut().item_spacing.y = 5.0;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(self.translator.text("agent.preferences.title"))
                    .font(ui_kit::semibold_font(13.0))
                    .color(colors.text),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui_kit::ghost_button(
                    ui,
                    colors,
                    "preferences-close-x",
                    Some(icons::X),
                    None,
                    None,
                    24.0,
                )
                .on_hover_text(self.translator.text("agent.advanced.close"))
                .clicked()
                {
                    ui.close();
                }
            });
        });
        Self::render_preferences_divider(ui, colors);

        ui.label(
            RichText::new(self.translator.text("agent.preferences.language"))
                .font(ui_kit::semibold_font(11.0))
                .color(colors.secondary),
        );
        let mut selected_language = self.translator.language();
        let language_options = [
            (Language::ZhCn, self.translator.text("language.zh-CN")),
            (Language::EnUs, self.translator.text("language.en-US")),
        ];
        if let Some(next_language) = ui_kit::segmented(
            ui,
            colors,
            "pref-language-segmented",
            &language_options,
            &mut selected_language,
            12.0,
        ) {
            self.set_language(next_language, ui.ctx());
        }

        ui.label(
            RichText::new(self.translator.text("agent.preferences.appearance"))
                .font(ui_kit::semibold_font(11.0))
                .color(colors.secondary),
        );
        let mut selected_appearance = self.appearance;
        let appearance_options = [
            (
                Appearance::System,
                self.translator.text(Appearance::System.label_key()),
            ),
            (
                Appearance::Light,
                self.translator.text(Appearance::Light.label_key()),
            ),
            (
                Appearance::Dark,
                self.translator.text(Appearance::Dark.label_key()),
            ),
        ];
        if let Some(next_appearance) = ui_kit::segmented(
            ui,
            colors,
            "pref-appearance-segmented",
            &appearance_options,
            &mut selected_appearance,
            11.5,
        ) {
            self.appearance = next_appearance;
            next_appearance.apply(ui.ctx());
        }

        Self::render_preferences_divider(ui, colors);
        self.render_preferences_actions(ui, colors);
        Self::render_preferences_divider(ui, colors);
        self.render_preferences_footer(ui, colors);
    }

    /// 渲染设置菜单中的控制权限入口；仅公版可配端点保留资源工具来源入口，固定中继定制版直接隐藏。
    fn render_preferences_actions(&mut self, ui: &mut egui::Ui, colors: Palette) {
        if ui_kit::list_row(
            ui,
            colors,
            "pref-control-permissions",
            Margin::symmetric(8, 6),
            |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.label(
                        RichText::new(icons::SHIELD_CHECK)
                            .font(ui_kit::body_font(14.0))
                            .color(colors.secondary),
                    );
                    ui.label(
                        RichText::new(self.translator.text("control.title"))
                            .font(ui_kit::body_font(13.0))
                            .color(colors.text),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(icons::CARET_RIGHT)
                                .font(ui_kit::body_font(13.0))
                                .color(colors.tertiary),
                        );
                    });
                });
            },
        )
        .clicked()
        {
            self.control_ui.open = true;
            ui.close();
        }
        if !matches!(self.profile.endpoint, EndpointPolicy::Fixed { .. })
            && ui_kit::list_row(
                ui,
                colors,
                "pref-resource-sources",
                Margin::symmetric(8, 6),
                |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        ui.label(
                            RichText::new(icons::SLIDERS)
                                .font(ui_kit::body_font(14.0))
                                .color(colors.secondary),
                        );
                        ui.label(
                            RichText::new(
                                self.translator.text("agent.preferences.resource_sources"),
                            )
                            .font(ui_kit::body_font(13.0))
                            .color(colors.text),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(icons::CARET_RIGHT)
                                    .font(ui_kit::body_font(13.0))
                                    .color(colors.tertiary),
                            );
                        });
                    });
                },
            )
            .clicked()
        {
            self.open_resource_settings();
            ui.close();
        }
    }

    fn current_control_state(&self) -> Option<SessionControlState> {
        self.controller_bindings
            .iter()
            .find(|binding| binding.controller_kind == ControllerKind::Ai)
            .and_then(|binding| binding.control_state.clone())
    }

    fn request_local_control(&mut self, mode: ControllerControlMode) {
        if self.control_ui.pending.is_some() {
            return;
        }
        self.control_ui.confirm_local = false;
        let Some(state) = self.current_control_state() else {
            return;
        };
        match self.permission_control.request_control(state, mode) {
            Ok(id) => {
                self.control_ui.last_request = Some(id);
                self.control_ui.pending = Some((id, Instant::now()));
                self.control_ui.error = None;
            }
            Err(error) => {
                self.diagnostics
                    .record_detail("control_request_error", error.to_string());
                self.control_ui.error = Some(self.translator.text("control.unavailable"));
            }
        }
    }

    fn save_default_control(&mut self, full: bool) {
        let Some(mut config) = self.control_ui.config.clone() else {
            return;
        };
        config.default_full_control = full;
        match save_config_for_product(
            &config,
            &self.profile,
            &self.config_path,
            self.explicit_config,
            &self.translator,
        ) {
            Ok(path) => {
                self.config_path = path;
                self.control_ui.config = Some(config);
                self.permission_control.set_default_full_control(full);
                self.control_ui.error = None;
            }
            Err(error) => self.control_ui.error = Some(error.to_string()),
        }
    }

    fn expire_control_request(&mut self) {
        if self
            .control_ui
            .pending
            .as_ref()
            .is_some_and(|(_, start)| start.elapsed() >= Duration::from_secs(5))
        {
            self.control_ui.pending = None;
            self.control_ui.error = Some(self.translator.text("control.failed"));
        }
    }

    #[allow(clippy::too_many_lines)]
    fn render_control_permissions(&mut self, ctx: &egui::Context) {
        self.expire_control_request();
        if !self.control_ui.open {
            return;
        }
        let colors = Palette::current(ctx);
        let (header_tone, pill_icon) = self.permission_visual_tone();
        let current_mode = self.current_control_state().map(|state| state.mode);
        let status_label = self
            .controller_control_mode_label()
            .unwrap_or_else(|| self.translator.text("control.waiting"));
        let response = ui_kit::modal("control-permissions", colors).show(ctx, |ui| {
            ui.set_min_width(404.0);
            ui.set_max_width(416.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                ui_kit::icon_tile(ui, colors, header_tone, icons::SHIELD_CHECK, 34.0, 18.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.label(
                        RichText::new(self.translator.text("control.title"))
                            .font(ui_kit::semibold_font(16.0))
                            .color(colors.text),
                    );
                    ui_kit::pill(
                        ui,
                        colors,
                        header_tone,
                        Some(pill_icon),
                        &status_label,
                        12.0,
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui_kit::ghost_button(
                        ui,
                        colors,
                        "control-close-x",
                        Some(icons::X),
                        None,
                        None,
                        28.0,
                    )
                    .clicked()
                    {
                        self.control_ui.open = false;
                        self.control_ui.confirm_default = false;
                        self.control_ui.confirm_local = false;
                    }
                });
            });
            ui.add_space(12.0);
            egui::ScrollArea::vertical()
                .id_salt("control-permissions-scroll")
                .max_height(210.0)
                .show(ui, |ui| {
                    let enabled = self.current_control_state().is_some_and(|state| {
                        !matches!(
                            state.mode,
                            ControllerControlMode::ReadOnly
                                | ControllerControlMode::ExternalApproval
                        )
                    }) && self.control_ui.pending.is_none();
                    let step_selected = matches!(
                        current_mode,
                        Some(ControllerControlMode::StepByStep | ControllerControlMode::Expired)
                    );
                    let full_selected = current_mode == Some(ControllerControlMode::FullAccess);
                    ui.add_enabled_ui(enabled, |ui| {
                        let card_width = ((ui.available_width() - 8.0) * 0.5).max(120.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.allocate_ui(Vec2::new(card_width, 46.0), |ui| {
                                if ui_kit::radio_card(
                                    ui,
                                    colors,
                                    "control-card-step",
                                    step_selected,
                                    Tone::Accent,
                                    icons::LIST_CHECKS,
                                    &self.translator.text("status.step_by_step"),
                                )
                                .clicked()
                                {
                                    self.request_local_control(ControllerControlMode::StepByStep);
                                }
                            });
                            ui.allocate_ui(Vec2::new(card_width, 46.0), |ui| {
                                if ui_kit::radio_card(
                                    ui,
                                    colors,
                                    "control-card-full",
                                    full_selected,
                                    Tone::Warning,
                                    icons::LIGHTNING,
                                    &self.translator.text("control.full"),
                                )
                                .clicked()
                                {
                                    self.control_ui.confirm_local = true;
                                    self.control_ui.confirm_default = false;
                                }
                            });
                        });
                    });
                    if self.control_ui.confirm_local {
                        ui.add_space(10.0);
                        let (confirmed, cancelled) = self.render_warning_confirm_banner(
                            ui,
                            colors,
                            &self.translator.text("control.confirm_local"),
                        );
                        if confirmed {
                            self.control_ui.confirm_local = false;
                            self.request_local_control(ControllerControlMode::FullAccess);
                        } else if cancelled {
                            self.control_ui.confirm_local = false;
                        }
                    }
                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(self.translator.text("control.default"))
                            .font(ui_kit::semibold_font(12.0))
                            .color(colors.secondary),
                    );
                    ui.add_space(6.0);
                    let full = self.permission_control.default_full_control();
                    let mut selected_default = full;
                    if let Some(next) = ui_kit::segmented(
                        ui,
                        colors,
                        "control-default-segmented",
                        &[
                            (false, self.translator.text("status.step_by_step")),
                            (true, self.translator.text("control.full")),
                        ],
                        &mut selected_default,
                        13.0,
                    ) {
                        if !next {
                            self.control_ui.confirm_default = false;
                            self.save_default_control(false);
                        } else if !full {
                            self.control_ui.confirm_default = true;
                            self.control_ui.confirm_local = false;
                        }
                    }
                    ui.add_space(6.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(self.translator.text("control.default_hint"))
                                .font(ui_kit::body_font(12.0))
                                .color(colors.secondary),
                        )
                        .wrap(),
                    );
                    if self.control_ui.confirm_default {
                        ui.add_space(10.0);
                        let (confirmed, cancelled) = self.render_warning_confirm_banner(
                            ui,
                            colors,
                            &self.translator.text("control.confirm_default"),
                        );
                        if confirmed {
                            self.control_ui.confirm_default = false;
                            self.save_default_control(true);
                        } else if cancelled {
                            self.control_ui.confirm_default = false;
                        }
                    }
                    if let Some(error) = &self.control_ui.error {
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(error)
                                .font(ui_kit::body_font(12.0))
                                .color(colors.danger_text),
                        );
                    }
                });
            ui.add_space(12.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui_kit::outline_button(
                    ui,
                    colors,
                    None,
                    &self.translator.text("control.close"),
                    Vec2::new(76.0, 32.0),
                )
                .clicked()
                {
                    self.control_ui.open = false;
                    self.control_ui.confirm_default = false;
                    self.control_ui.confirm_local = false;
                }
            });
        });
        if response.should_close() {
            self.control_ui.open = false;
            self.control_ui.confirm_default = false;
            self.control_ui.confirm_local = false;
        }
    }

    /// 渲染完全控制二次确认的内联琥珀警示条，返回 `(确认, 取消)`。
    fn render_warning_confirm_banner(
        &self,
        ui: &mut egui::Ui,
        colors: Palette,
        message: &str,
    ) -> (bool, bool) {
        let mut confirmed = false;
        let mut cancelled = false;
        Frame::new()
            .fill(colors.warning_soft)
            .stroke(Stroke::new(1.0, colors.warning))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0;
                    ui.label(
                        RichText::new(icons::WARNING)
                            .font(ui_kit::body_font(15.0))
                            .color(colors.warning_text),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(message)
                                .font(ui_kit::body_font(12.0))
                                .color(colors.text),
                        )
                        .wrap(),
                    );
                });
                ui.add_space(8.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if ui_kit::warning_button(
                        ui,
                        colors,
                        &self.translator.text("control.confirm"),
                        Vec2::new(72.0, 30.0),
                    )
                    .clicked()
                    {
                        confirmed = true;
                    }
                    if ui_kit::outline_button(
                        ui,
                        colors,
                        None,
                        &self.translator.text("control.cancel"),
                        Vec2::new(72.0, 30.0),
                    )
                    .clicked()
                    {
                        cancelled = true;
                    }
                });
            });
        (confirmed, cancelled)
    }

    /// 渲染停止确认框。
    #[allow(clippy::too_many_lines)]
    fn render_stop_confirmation(&mut self, ctx: &egui::Context) {
        let colors = Palette::current(ctx);
        if !self.show_stop_confirmation {
            return;
        }
        let modal = ui_kit::modal("agent-stop-confirmation", colors);
        let response = modal.show(ctx, |ui| {
            let active = self.active_connections > 0;
            let (title_key, subtitle_key, message_key, confirm_key, cancel_key) = if active {
                (
                    "agent.stop.title",
                    "agent.stop.subtitle",
                    "agent.stop.message",
                    "agent.stop.confirm",
                    "agent.stop.cancel",
                )
            } else {
                (
                    "agent.exit.title",
                    "agent.exit.subtitle",
                    "agent.exit.message",
                    "agent.exit.confirm",
                    "agent.exit.cancel",
                )
            };
            ui.set_min_width(396.0);
            ui.set_max_width(416.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                ui_kit::icon_tile(
                    ui,
                    colors,
                    if active { Tone::Danger } else { Tone::Warning },
                    icons::WARNING,
                    38.0,
                    20.0,
                );
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(
                        RichText::new(self.translator.text(title_key))
                            .font(ui_kit::semibold_font(17.0))
                            .color(colors.text),
                    );
                    ui.label(
                        RichText::new(self.translator.text(subtitle_key))
                            .font(ui_kit::body_font(12.0))
                            .color(colors.secondary),
                    );
                });
            });
            ui.add_space(14.0);
            Frame::new()
                .fill(colors.surface_inset)
                .stroke(Stroke::new(1.0, colors.border))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(14, 12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.add(
                        egui::Label::new(
                            RichText::new(self.translator.text(message_key))
                                .font(ui_kit::body_font(13.0))
                                .color(colors.text),
                        )
                        .wrap(),
                    );
                });
            ui.add_space(16.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if ui_kit::danger_button(
                    ui,
                    colors,
                    None,
                    &self.translator.text(confirm_key),
                    Vec2::new(112.0, 36.0),
                )
                .clicked()
                {
                    self.stop_and_close(ctx);
                }
                if ui_kit::outline_button(
                    ui,
                    colors,
                    None,
                    &self.translator.text(cancel_key),
                    Vec2::new(112.0, 36.0),
                )
                .clicked()
                {
                    self.show_stop_confirmation = false;
                }
            });
        });
        if response.should_close() {
            self.show_stop_confirmation = false;
        }
    }
}

/// 把首次配置错误整理为适合紧凑界面展示的单行提示。
fn setup_error_message(error: &str, translator: &Translator) -> String {
    if error.contains("Agent 配置文件不存在：")
        || error.contains("Agent configuration file does not exist")
    {
        return translator.text("agent.setup.missing_config");
    }
    error.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 将控制码统一显示为连字符分隔的三位一组，和复制值保持一致。
fn display_pairing_code(code: &str) -> String {
    remoteops_domain::PairingCode::parse(code)
        .map_or_else(|_| code.to_owned(), |value| value.display_grouped())
}

/// 返回控制码距离租约到期的剩余秒数；已过期时返回 None。
fn pairing_code_remaining_seconds(expires_at: &DateTime<Utc>, now: &DateTime<Utc>) -> Option<i64> {
    let seconds = (*expires_at - *now).num_seconds();
    (seconds > 0).then_some(seconds)
}

/// 格式化控制码倒计时，最多显示到小时级别。
fn format_countdown(seconds: i64) -> String {
    let hours = seconds / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let seconds = seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

/// 返回适合当前界面语言的短标签。
fn target_ui_language(language: Language) -> remoteops_domain::TargetUiLanguage {
    match language {
        Language::ZhCn => remoteops_domain::TargetUiLanguage::ZhCn,
        Language::EnUs => remoteops_domain::TargetUiLanguage::EnUs,
    }
}

fn language_from_target_ui(language: Option<remoteops_domain::TargetUiLanguage>) -> Language {
    match language {
        Some(remoteops_domain::TargetUiLanguage::EnUs) => Language::EnUs,
        Some(remoteops_domain::TargetUiLanguage::ZhCn) | None => Language::ZhCn,
    }
}

/// 返回进程提升状态的界面文本。
fn elevation_label(elevated: Option<bool>, translator: &Translator) -> String {
    translator.text(match elevated {
        Some(true) => "agent.elevation.elevated",
        Some(false) => "agent.elevation.not_elevated",
        None => "agent.elevation.unknown",
    })
}

/// 检测当前 GUI 进程是否已提升权限，并避免创建可见控制台窗口。
fn detect_elevated() -> Option<bool> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt as _;

        let output = std::process::Command::new("whoami.exe")
            .args(["/groups", "/fo", "csv", "/nh"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        let groups = String::from_utf8_lossy(&output.stdout);
        Some(groups.contains("S-1-16-12288") || groups.contains("S-1-16-16384"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .map(|user_id| user_id.trim() == "0")
    }
}

/// 根据显示器和窗口最终外框计算屏幕中心位置。
fn centered_window_position(monitor_size: Vec2, outer_size: Vec2) -> egui::Pos2 {
    egui::pos2(
        ((monitor_size.x - outer_size.x) / 2.0).max(0.0),
        ((monitor_size.y - outer_size.y) / 2.0).max(0.0),
    )
}

/// 判断窗口外框是否已经完成启动阶段的尺寸调整。
fn window_size_is_stable(previous: Vec2, current: Vec2) -> bool {
    (previous.x - current.x).abs() <= 1.0 && (previous.y - current.y).abs() <= 1.0
}

impl eframe::App for RemoteOpsAgentApp {
    #[allow(clippy::too_many_lines)]
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.sync_window_caption_color(&ctx);
        let is_setup = self.setup.is_some();
        let (required_size, background) = if is_setup {
            (SETUP_WINDOW_SIZE, Palette::current(&ctx).background)
        } else {
            (self.running_size(), Palette::current(&ctx).background)
        };
        if self.layout_is_setup != Some(is_setup) {
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(required_size));
            ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(required_size));
            ctx.send_viewport_cmd(ViewportCommand::MaxInnerSize(required_size));
            ctx.send_viewport_cmd(ViewportCommand::Resizable(false));
            ctx.send_viewport_cmd(ViewportCommand::EnableButtons {
                close: true,
                minimized: true,
                maximize: false,
            });
            ctx.send_viewport_cmd(ViewportCommand::Maximized(false));
            self.layout_is_setup = Some(is_setup);
            self.window_centering = WindowCenteringState::default();
        }
        if let WindowCenteringState::Waiting {
            metrics_recorded,
            previous_outer_size,
            attempts,
        } = &mut self.window_centering
        {
            let metrics = ctx.input(|input| {
                let viewport = input.viewport();
                Some((
                    viewport.native_pixels_per_point?,
                    viewport.monitor_size?,
                    viewport.outer_rect?,
                ))
            });
            if !*metrics_recorded && let Some((scale, monitor_size, outer_rect)) = metrics {
                self.diagnostics.record_detail(
                    "window_metrics",
                    format!("scale={scale}; monitor={monitor_size:?}; outer={outer_rect:?}"),
                );
                *metrics_recorded = true;
            }
            let viewport_metrics = ctx.input(|input| {
                let viewport = input.viewport();
                Some((
                    viewport.monitor_size?,
                    viewport.inner_rect?.size(),
                    viewport.outer_rect?.size(),
                ))
            });
            if let Some((monitor_size, inner_size, outer_size)) = viewport_metrics {
                if !window_size_is_stable(required_size, inner_size) {
                    *previous_outer_size = None;
                    *attempts = attempts.saturating_add(1);
                    if *attempts < 120 {
                        ctx.request_repaint_after(Duration::from_millis(16));
                    } else {
                        self.window_centering = WindowCenteringState::Complete;
                    }
                } else if previous_outer_size
                    .is_some_and(|previous| window_size_is_stable(previous, outer_size))
                {
                    let position = centered_window_position(monitor_size, outer_size);
                    ctx.send_viewport_cmd(ViewportCommand::OuterPosition(position));
                    self.diagnostics.record_detail(
                        "window_centered",
                        format!("position={position:?}; outer_size={outer_size:?}"),
                    );
                    self.window_centering = WindowCenteringState::Complete;
                } else {
                    *previous_outer_size = Some(outer_size);
                    *attempts = attempts.saturating_add(1);
                    if *attempts < 120 {
                        ctx.request_repaint_after(Duration::from_millis(16));
                    } else {
                        self.window_centering = WindowCenteringState::Complete;
                    }
                }
            }
        }
        if is_setup {
            if ctx.input(|input| input.viewport().close_requested()) {
                self.allow_close = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            egui::CentralPanel::default()
                .frame(Frame::new().fill(background).inner_margin(Margin::ZERO))
                .show(ui, |ui| self.render_setup(ui));
            ctx.request_repaint_after(Duration::from_secs(1));
            return;
        }
        if self.receive_events() {
            ctx.request_repaint();
        }
        // 加载动画仅在控制码区域可见时请求重绘；其余状态按秒刷新。
        ctx.request_repaint_after(Duration::from_secs(1));
        let shutdown_requested = *self.shutdown.borrow();
        if shutdown_requested {
            self.finish_shutdown_if_ready(&ctx);
        }
        if matches!(self.status, UiStatus::Stopped) && !self.allow_close && !shutdown_requested {
            self.allow_close = true;
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
        if ctx.input(|input| input.viewport().close_requested()) && !self.allow_close {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            if !shutdown_requested {
                if matches!(self.status, UiStatus::Stopped | UiStatus::Failed(_)) {
                    self.allow_close = true;
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                } else {
                    self.show_stop_confirmation = true;
                }
            }
        }
        if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.log_drawer_open = false;
        }
        if self.log_drawer_open {
            self.render_log_page(ui);
        } else {
            self.render_main(ui);
        }
        self.render_control_permissions(&ctx);
        self.render_stop_confirmation(&ctx);
        self.render_advanced_settings(&ctx);
        self.render_resource_settings(&ctx);
        self.render_certificate_confirmation(&ctx);
        ctx.request_repaint_after(Duration::from_secs(1));
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(
            storage,
            "remoteops_agent_gui_settings",
            &AgentGuiSettings {
                language: Some(self.translator.language()),
                appearance: Some(self.appearance),
            },
        );
    }
}

impl Drop for RemoteOpsAgentApp {
    fn drop(&mut self) {
        self.events.close();
        let _ = self.shutdown.send(true);
    }
}

/// 在发送任何 `RemoteOps` 凭据前检查系统信任链或固定证书指纹。
fn spawn_trust_bootstrap(
    sender: &Sender<TrustBootstrapEvent>,
    config: AgentConfig,
    language: Language,
) -> Option<JoinHandle<()>> {
    let thread_sender = sender.clone();
    match std::thread::Builder::new()
        .name("remoteops-agent-tls-bootstrap".to_owned())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let event = match runtime {
                Ok(runtime) => runtime.block_on(async {
                    if let Some(fingerprint) = config.tls_fingerprint.as_deref() {
                        match load_pinned_client_config(
                            &config.relay,
                            &config.server_name,
                            fingerprint,
                        )
                        .await
                        {
                            Ok(_) => TrustBootstrapEvent::Ready(config),
                            Err(error) => {
                                match probe_server_certificate(&config.relay, &config.server_name)
                                    .await
                                {
                                    Ok(probe) => TrustBootstrapEvent::ConfirmationRequired {
                                        config,
                                        fingerprint: probe.sha256_fingerprint,
                                        reason: error.to_string(),
                                    },
                                    Err(_) => TrustBootstrapEvent::Ready(config),
                                }
                            }
                        }
                    } else {
                        let native_result = match load_native_client_config() {
                            Ok(client_config) => {
                                connect_tls(&config.relay, &config.server_name, client_config)
                                    .await
                                    .map(|_| ())
                                    .map_err(|error| error.to_string())
                            }
                            Err(error) => Err(error.to_string()),
                        };
                        match native_result {
                            Ok(()) => TrustBootstrapEvent::Ready(config),
                            Err(reason) => {
                                match probe_server_certificate(&config.relay, &config.server_name)
                                    .await
                                {
                                    Ok(probe) => TrustBootstrapEvent::ConfirmationRequired {
                                        config,
                                        fingerprint: probe.sha256_fingerprint,
                                        reason,
                                    },
                                    Err(_) => TrustBootstrapEvent::Ready(config),
                                }
                            }
                        }
                    }
                }),
                Err(error) => TrustBootstrapEvent::Failed(
                    Translator::new(language)
                        .text_with("agent.error.tls_runtime", &[("error", &error.to_string())]),
                ),
            };
            let _ = thread_sender.send(event);
        }) {
        Ok(handle) => Some(handle),
        Err(error) => {
            let _ = sender.send(TrustBootstrapEvent::Failed(
                Translator::new(language)
                    .text_with("agent.error.tls_thread", &[("error", &error.to_string())]),
            ));
            None
        }
    }
}

/// 启动真实 Agent 后台线程。
fn spawn_live(
    event_sender: &AgentEventSender,
    config: AgentConfig,
    shutdown_receiver: watch::Receiver<bool>,
    permission_control: AgentPermissionControl,
    profile: ProductProfile,
    ui_language: remoteops_agent::AgentUiLanguage,
    test_key_fingerprint: Option<String>,
) -> Option<JoinHandle<()>> {
    let thread_sender = event_sender.clone();
    let fallback_language = language_from_target_ui(ui_language.get());
    match std::thread::Builder::new()
        .name("remoteops-agent-runtime".to_owned())
        .spawn(move || {
            initialize_tracing();
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(2)
                .thread_name("remoteops-agent-worker")
                .build();
            let runtime_language = language_from_target_ui(ui_language.get());
            let mut options =
                AgentRuntimeOptions::interactive(profile).with_ui_language(ui_language);
            options.test_key_fingerprint = test_key_fingerprint;
            let result = match runtime {
                Ok(runtime) => runtime.block_on(run_agent_with_bounded_scoped_options(
                    config,
                    thread_sender.clone(),
                    shutdown_receiver,
                    permission_control,
                    options,
                )),
                Err(error) => Err(anyhow::anyhow!(
                    "{}",
                    Translator::new(runtime_language)
                        .text_with("agent.error.runtime", &[("error", &error.to_string())])
                )),
            };
            if let Err(error) = result {
                thread_sender.send(AgentEvent::Failed {
                    message: error.to_string(),
                });
            }
        }) {
        Ok(handle) => Some(handle),
        Err(error) => {
            event_sender.send(AgentEvent::Failed {
                message: Translator::new(fallback_language).text_with(
                    "agent.error.worker_thread",
                    &[("error", &error.to_string())],
                ),
            });
            None
        }
    }
}

/// 演示使用与真实连接相同的绑定状态驱动权限展示。
fn demo_controller_binding() -> AgentControllerBinding {
    AgentControllerBinding {
        installation_grant: None,
        disconnect_target: None,
        owner_id: remoteops_domain::ControllerOwnerId::new(),
        controller_kind: ControllerKind::Ai,
        permission_mode: remoteops_domain::PermissionMode::ApprovalRequired,
        controller_control_mode: Some(ControllerControlMode::FullAccess),
        control_state: Some(SessionControlState {
            initialization_pending: false,
            session_id: remoteops_domain::SessionId::new(),
            controller_id: remoteops_domain::ControllerInstanceId::new(),
            agent_generation: 1,
            controller_generation: 1,
            revision: 1,
            mode: ControllerControlMode::FullAccess,
            source: Some(ControlSource::Mcp),
            expires_at: None,
        }),
        full_access_authorized_locally: false,
    }
}

/// 启动不连接网络的视觉验收后台。
fn spawn_demo(
    event_sender: &AgentEventSender,
    config: AgentConfig,
    shutdown_receiver: watch::Receiver<bool>,
    ui_language: remoteops_agent::AgentUiLanguage,
) -> Option<JoinHandle<()>> {
    let thread_sender = event_sender.clone();
    let fallback_language = language_from_target_ui(ui_language.get());
    match std::thread::Builder::new()
        .name("remoteops-agent-demo".to_owned())
        .spawn(move || {
            thread_sender.send(AgentEvent::Started {
                agent_instance_id: AgentInstanceId::new(),
                relay: config.relay,
                transfer_root: config.transfer_root,
                capabilities: CapabilitySet::new([
                    Capability::WindowsPowerShell,
                    Capability::Ssh,
                    Capability::Serial,
                    Capability::FileTransfer,
                ]),
            });
            // 演示模式保留短暂加载阶段，便于验收控制码获取动画。
            let loading_seconds = std::env::var("REMOTEOPS_DEMO_LOADING_SECONDS")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(2)
                .min(120);
            std::thread::sleep(Duration::from_secs(loading_seconds));
            thread_sender.send(AgentEvent::Connected {
                latest_update: None,
                pairing_code: "482-915-307".to_owned(),
                lease_expires_at: Utc::now() + chrono::Duration::minutes(10),
            });
            thread_sender.send(AgentEvent::ControllerCountChanged {
                active_connections: 1,
            });
            thread_sender.send(AgentEvent::ControllerBindingsChanged {
                bindings: vec![demo_controller_binding()],
            });
            // 保留空闲时间，并循环演示执行、成功与失败，便于观察固定布局。
            std::thread::sleep(Duration::from_secs(6));
            for index in 0_u32.. {
                if *shutdown_receiver.borrow() {
                    break;
                }
                let request_id = RequestId::new();
                let translator = Translator::new(language_from_target_ui(ui_language.get()));
                thread_sender.send(AgentEvent::OperationStateChanged {
                    request_id,
                    state: AgentOperationState::Running,
                });
                thread_sender.send(AgentEvent::OperationLog(AgentOperationLog {
                    repetition: None,
                    request_id: Some(request_id),
                    occurred_at: Utc::now(),
                    level: AgentLogLevel::Running,
                    message: translator.text("agent.demo.op_started"),
                }));
                std::thread::sleep(Duration::from_secs(4));
                if *shutdown_receiver.borrow() {
                    break;
                }
                let failed = index % 3 == 2;
                let translator = Translator::new(language_from_target_ui(ui_language.get()));
                thread_sender.send(AgentEvent::OperationLog(AgentOperationLog {
                    repetition: None,
                    request_id: Some(request_id),
                    occurred_at: Utc::now(),
                    level: if failed {
                        AgentLogLevel::Error
                    } else {
                        AgentLogLevel::Success
                    },
                    message: translator.text(if failed {
                        "agent.demo.op_failed"
                    } else {
                        "agent.demo.op_succeeded"
                    }),
                }));
                thread_sender.send(AgentEvent::OperationStateChanged {
                    request_id,
                    state: if failed {
                        AgentOperationState::Failed
                    } else {
                        AgentOperationState::Succeeded
                    },
                });
                std::thread::sleep(Duration::from_secs(6));
            }
        }) {
        Ok(handle) => Some(handle),
        Err(error) => {
            event_sender.send(AgentEvent::Failed {
                message: Translator::new(fallback_language)
                    .text_with("agent.error.demo_thread", &[("error", &error.to_string())]),
            });
            None
        }
    }
}

/// 尝试按候选列表加载首个存在的系统字体文件。
fn load_first_font(fonts: &mut FontDefinitions, name: &str, candidates: &[&str]) -> bool {
    for candidate in candidates {
        if let Ok(bytes) = std::fs::read(candidate) {
            fonts
                .font_data
                .insert(name.to_owned(), egui::FontData::from_owned(bytes).into());
            return true;
        }
    }
    false
}

/// 配置中文、Semibold、等宽控制码和 Phosphor 图标字体；系统字体缺失时优雅回落。
fn configure_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    if load_first_font(
        &mut fonts,
        "remoteops_zh",
        &[
            r"C:\Windows\Fonts\msyh.ttc",
            r"C:\Windows\Fonts\msyh.ttf",
            r"C:\Windows\Fonts\simhei.ttf",
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/STHeiti Light.ttc",
        ],
    ) {
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "remoteops_zh".to_owned());
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .insert(0, "remoteops_zh".to_owned());
    }
    if load_first_font(
        &mut fonts,
        "remoteops_body",
        &[
            r"C:\Windows\Fonts\segoeui.ttf",
            "/System/Library/Fonts/Supplemental/Arial.ttf",
        ],
    ) {
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "remoteops_body".to_owned());
    }
    // 先注册图标字体，使后续派生的 display / semibold / code 字族也能直接渲染 Phosphor 图标。
    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
    register_derived_font_families(&mut fonts);
    ctx.set_fonts(fonts);
}

/// 在基础正文字族与图标字族就绪后，注册粗体、半粗体与等宽控制码三个派生字族。
fn register_derived_font_families(fonts: &mut FontDefinitions) {
    let proportional_base = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    let mut display_fonts = proportional_base.clone();
    let mut semibold_fonts = proportional_base;

    let has_zh_bold = load_first_font(
        fonts,
        "remoteops_zh_bold",
        &[
            r"C:\Windows\Fonts\msyhbd.ttc",
            "/System/Library/Fonts/STHeiti Medium.ttc",
        ],
    );
    // 粗体与半粗体独立注册：egui 的 strong() 只增强颜色，不切换字重。
    if load_first_font(
        fonts,
        "remoteops_display",
        &[
            r"C:\Windows\Fonts\segoeuib.ttf",
            "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
        ],
    ) {
        display_fonts.insert(0, "remoteops_display".to_owned());
    }
    if has_zh_bold {
        display_fonts.insert(1.min(display_fonts.len()), "remoteops_zh_bold".to_owned());
    }

    let has_semibold = load_first_font(
        fonts,
        "remoteops_semibold",
        &[
            r"C:\Windows\Fonts\seguisb.ttf",
            r"C:\Windows\Fonts\segoeuib.ttf",
            "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
        ],
    );
    if has_semibold {
        semibold_fonts.insert(0, "remoteops_semibold".to_owned());
    }
    if has_zh_bold {
        let insert_at = usize::from(has_semibold).min(semibold_fonts.len());
        semibold_fonts.insert(insert_at, "remoteops_zh_bold".to_owned());
    }

    // 等宽粗体优先用于控制码与计数标签，便于口头核对 I/l/1 与 O/0。
    let mut code_fonts = fonts
        .families
        .get(&FontFamily::Monospace)
        .cloned()
        .unwrap_or_default();
    if load_first_font(
        fonts,
        "remoteops_code",
        &[
            r"C:\Windows\Fonts\consolab.ttf",
            r"C:\Windows\Fonts\consola.ttf",
            "/System/Library/Fonts/Menlo.ttc",
            "/System/Library/Fonts/Supplemental/Courier New Bold.ttf",
        ],
    ) {
        code_fonts.insert(0, "remoteops_code".to_owned());
    }
    if !code_fonts.iter().any(|name| name == "phosphor") {
        code_fonts.push("phosphor".to_owned());
    }

    fonts
        .families
        .insert(FontFamily::Name("display".into()), display_fonts);
    fonts
        .families
        .insert(FontFamily::Name("semibold".into()), semibold_fonts);
    fonts
        .families
        .insert(FontFamily::Name("code".into()), code_fonts);
}

/// 应用简洁、清晰的 Windows 工具型界面样式。
fn install_style(ctx: &egui::Context) {
    appearance::install_style(ctx);
}

/// 安装 GUI 进程级 panic 记录器，保留默认终端输出行为。
fn install_panic_reporter() {
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        write_panic_report(panic_info);
        previous_hook(panic_info);
    }));
}

/// 返回按优先级排列的本地诊断目录。
fn diagnostic_directories() -> Vec<PathBuf> {
    if let Some(profile) = DIAGNOSTIC_PRODUCT
        .get()
        .filter(|p| !p.legacy_remoteops_paths)
    {
        return vec![
            profile.paths().diagnostics,
            std::env::temp_dir()
                .join(&profile.directory_name)
                .join("logs"),
        ];
    }
    let mut directories = Vec::new();
    if let Some(directory) = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|parent| parent.join("logs")))
    {
        directories.push(directory);
    }
    if let Some(directory) = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|path| path.join("RemoteOps").join("logs"))
        && !directories.contains(&directory)
    {
        directories.push(directory);
    }
    let fallback = std::env::temp_dir().join("RemoteOps").join("logs");
    if !directories.contains(&fallback) {
        directories.push(fallback);
    }
    directories
}

/// 把诊断文本写入第一个可用目录。
fn write_diagnostic_report(file_name: &str, report: &str) -> Option<PathBuf> {
    let report = remoteops_agent::redact_diagnostic(report);
    for directory in diagnostic_directories() {
        if std::fs::create_dir_all(&directory).is_ok() {
            let path = directory.join(file_name);
            if std::fs::write(&path, &report).is_ok() {
                return Some(path);
            }
        }
    }
    None
}

/// 记录 GUI 初始化阶段，帮助定位原生窗口回调中的异常。
#[derive(Clone)]
struct StartupDiagnostics {
    /// 当前运行诊断文件路径。
    path: Option<PathBuf>,
}

impl StartupDiagnostics {
    /// 创建当前进程的启动诊断文件。
    fn start() -> Self {
        let timestamp = Utc::now().format("%Y%m%d-%H%M%S");
        let file_name = format!("agent-gui-runtime-{timestamp}-{}.log", std::process::id());
        let report = format!(
            "{} runtime diagnostics\nbase_gui_version: {}\ntime_utc: {}\nprocess_id: {}\nstage: process_started\n",
            diagnostic_identity(),
            env!("CARGO_PKG_VERSION"),
            Utc::now().to_rfc3339(),
            std::process::id()
        );
        Self {
            path: write_diagnostic_report(&file_name, &report),
        }
    }

    /// 追加不包含配置和凭据的启动阶段标记。
    fn record(&self, stage: &str) {
        let Some(path) = &self.path else {
            return;
        };
        let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(path) else {
            return;
        };
        let _ = writeln!(file, "time_utc: {}", Utc::now().to_rfc3339());
        let _ = writeln!(file, "stage: {stage}");
    }

    /// 追加已约束为本地枚举或图形适配器元数据的诊断字段。
    fn record_detail(&self, key: &str, value: impl std::fmt::Display) {
        let Some(path) = &self.path else {
            return;
        };
        let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(path) else {
            return;
        };
        let value =
            remoteops_agent::redact_diagnostic(&value.to_string()).replace(['\r', '\n'], " ");
        let _ = writeln!(file, "{key}: {value}");
    }

    /// 记录原生窗口初始化返回的错误，避免无控制台构建丢失根因。
    fn record_native_window_error(&self, error: &eframe::Error) {
        let Some(path) = &self.path else {
            return;
        };
        let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(path) else {
            return;
        };
        let _ = writeln!(file, "time_utc: {}", Utc::now().to_rfc3339());
        let _ = writeln!(file, "stage: native_window_returned_error");
        let _ = write!(
            file,
            "{}",
            remoteops_agent::redact_diagnostic(&format_native_window_error(error))
        );
    }
}

/// Windows 优先尝试 DirectX 12；仅默认启动失败时另启 Glow 兼容进程。
fn default_renderer() -> eframe::Renderer {
    if cfg!(target_os = "windows") {
        eframe::Renderer::Wgpu
    } else {
        eframe::Renderer::Glow
    }
}

/// 把 WGPU 限制到 Windows 原生 DirectX 12，允许系统在无显卡时选择软件适配器。
#[cfg(target_os = "windows")]
fn configure_windows_wgpu(options: &mut eframe::NativeOptions) {
    options.wgpu_options.surface = eframe::egui_wgpu::SurfaceConfig::LOW_LATENCY;
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
        setup.instance_descriptor.backends = eframe::wgpu::Backends::DX12;
        setup.power_preference = eframe::wgpu::PowerPreference::LowPower;
    }
}

/// 在没有控制台的正式构建中显示启动失败原因和日志位置。
#[cfg(target_os = "windows")]
fn show_native_startup_error(
    renderer: eframe::Renderer,
    error: &eframe::Error,
    diagnostics: &StartupDiagnostics,
    language: Language,
) {
    let translator = Translator::new(language);
    let log_path = diagnostics.path.as_ref().map_or_else(
        || translator.text("agent.startup.no_log"),
        |path| path.display().to_string(),
    );
    let title = translator.text_with(
        "agent.startup.failed_title",
        &[("identity", &diagnostic_identity())],
    );
    let description = translator.text_with(
        "agent.startup.failed_body",
        &[
            ("title", &title),
            ("renderer", &renderer.to_string()),
            ("error", &error.to_string()),
            ("log_path", &log_path),
        ],
    );
    let _ = rfd::MessageDialog::new()
        .set_title(title)
        .set_description(description)
        .set_level(rfd::MessageLevel::Error)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
}

/// 非 Windows 平台保留错误返回，不额外引入系统对话框行为。
#[cfg(not(target_os = "windows"))]
fn show_native_startup_error(
    _renderer: eframe::Renderer,
    _error: &eframe::Error,
    _diagnostics: &StartupDiagnostics,
    _language: Language,
) {
}

/// 格式化原生窗口错误，同时保留用户可读信息和具体错误类型。
fn format_native_window_error(error: &eframe::Error) -> String {
    format!("error_display: {error}\nerror_debug: {error:?}\n")
}

/// 将窗口回调中的 panic 写入 EXE 同级诊断目录。
fn write_panic_report(panic_info: &std::panic::PanicHookInfo<'_>) {
    let payload = panic_info
        .payload()
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| {
            panic_info
                .payload()
                .downcast_ref::<String>()
                .map(String::as_str)
        })
        .unwrap_or("<non-string panic payload>");
    let location = panic_info.location().map_or_else(
        || "<unknown>".to_owned(),
        |location| {
            format!(
                "{}:{}:{}",
                location.file(),
                location.line(),
                location.column()
            )
        },
    );
    let mut report = String::new();
    let _ = writeln!(report, "{} panic report", diagnostic_identity());
    let _ = writeln!(report, "base_gui_version: {}", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(report, "time_utc: {}", Utc::now().to_rfc3339());
    let _ = writeln!(report, "process_id: {}", std::process::id());
    let _ = writeln!(report, "location: {location}");
    let _ = writeln!(report, "message: {payload}");
    let _ = writeln!(report, "backtrace:\n{}", Backtrace::force_capture());

    let timestamp = Utc::now().format("%Y%m%d-%H%M%S");
    let file_name = format!("agent-gui-crash-{timestamp}-{}.log", std::process::id());
    let _ = write_diagnostic_report(&file_name, &report);
}

/// 创建 Windows Agent GUI 使用的原生窗口配置。
fn agent_native_options(renderer: eframe::Renderer, initial_setup: bool) -> eframe::NativeOptions {
    let initial_size = if initial_setup {
        SETUP_WINDOW_SIZE
    } else {
        RUNNING_WINDOW_SIZE
    };
    #[allow(unused_mut)] // 仅 Windows 配置 WGPU 和事件循环时需要可变。
    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("remoteops-agent-gui")
            .with_icon(brand_icon_data())
            .with_inner_size(initial_size)
            .with_min_inner_size(initial_size)
            .with_max_inner_size(initial_size)
            .with_resizable(false)
            .with_maximize_button(false)
            .with_drag_and_drop(false),
        centered: true,
        run_and_return: true,
        persist_window: false,
        renderer,
        ..Default::default()
    };
    #[cfg(target_os = "windows")]
    {
        if renderer == eframe::Renderer::Wgpu {
            configure_windows_wgpu(&mut options);
        }
        options.event_loop_builder = Some(Box::new(|builder| {
            use winit::platform::windows::EventLoopBuilderExtWindows as _;

            builder.with_any_thread(true);
        }));
    }
    options
}

/// 在当前线程运行完整 GUI 生命周期，并返回明确的进程退出状态。
fn run_gui(
    args: Args,
    diagnostics: &StartupDiagnostics,
    profile: ProductProfile,
    options: GuiOptions,
) -> GuiOutcome {
    diagnostics.record("ui_thread_started");
    let renderer = args.renderer;
    let automatic_renderer = args.automatic_renderer;
    diagnostics.record_detail("renderer_automatic", automatic_renderer);
    let requested_language = args.lang;
    // 显式演示配置使用独立偏好文件，不读取或覆盖日常 Agent 的界面设置。
    let demo_persistence = args
        .demo
        .then(|| {
            args.config
                .as_ref()
                .map(|path| path.with_file_name("demo-gui.ron"))
        })
        .flatten();
    let test_key_fingerprint = args.test_key_fingerprint.clone();
    let startup = args.into_product_startup(&profile);
    let initial_setup = matches!(&startup, StartupState::Setup(_));
    diagnostics.record_detail("renderer", renderer);
    let mut native_options = agent_native_options(renderer, initial_setup);
    native_options.viewport = native_options.viewport.with_app_id(profile.id.clone());
    if let Some(bytes) = options.icon_png
        && let Ok(icon) = eframe::icon_data::from_png_bytes(bytes)
    {
        native_options.viewport = native_options.viewport.with_icon(icon);
    }
    if !profile.legacy_remoteops_paths {
        native_options.persistence_path = Some(profile.paths().gui_preferences);
    }
    if !initial_setup {
        let size = options.running_size();
        native_options.viewport = native_options
            .viewport
            .with_inner_size(size)
            .with_min_inner_size(size)
            .with_max_inner_size(size);
    }
    if let Some(path) = demo_persistence {
        native_options.persistence_path = Some(path);
    }
    diagnostics.record("event_loop_configured");
    let mut translator =
        Translator::new(requested_language.unwrap_or_else(Language::detect_system));
    if let Ok(path) = std::env::var(format!("{}_LANG_FILE", profile.env_prefix)) {
        let _ = translator.overlay_file(path);
    }
    apply_product_texts(&mut translator, &profile, &options);
    let title = agent_window_title(&translator, &profile);
    let app_diagnostics = diagnostics.clone();
    diagnostics.record("starting_native_window");
    let app_started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let creation_started = app_started.clone();
    let result = eframe::run_native(
        &title,
        native_options,
        Box::new(move |cc| {
            // 回调一旦进入就不能重启产品，避免重复连接或恢复运行中的操作。
            creation_started.store(true, std::sync::atomic::Ordering::SeqCst);
            app_diagnostics.record("app_creator_started");
            if let Some(render_state) = &cc.wgpu_render_state {
                let adapter = render_state.adapter.get_info();
                app_diagnostics.record_detail("wgpu_backend", format!("{:?}", adapter.backend));
                app_diagnostics
                    .record_detail("wgpu_device_type", format!("{:?}", adapter.device_type));
                app_diagnostics.record_detail("wgpu_adapter_name", &adapter.name);
                app_diagnostics.record_detail("wgpu_driver", &adapter.driver);
                app_diagnostics.record_detail("wgpu_driver_info", &adapter.driver_info);
            }
            let app = RemoteOpsAgentApp::new(
                cc,
                startup,
                requested_language,
                app_diagnostics.clone(),
                profile,
                options,
                test_key_fingerprint,
            );
            app_diagnostics.record("app_created");
            Ok(Box::new(app))
        }),
    );
    match result {
        Ok(()) => {
            diagnostics.record("native_window_closed");
            GuiOutcome::Finished(std::process::ExitCode::SUCCESS)
        }
        Err(error) => native_window_failure(
            renderer,
            automatic_renderer,
            app_started.load(std::sync::atomic::Ordering::SeqCst),
            &error,
            diagnostics,
            translator.language(),
        ),
    }
}

/// 在应用创建前的默认 WGPU 错误中请求回退，其余错误保持原退出流程。
fn native_window_failure(
    renderer: eframe::Renderer,
    automatic: bool,
    app_started: bool,
    error: &eframe::Error,
    diagnostics: &StartupDiagnostics,
    language: Language,
) -> GuiOutcome {
    diagnostics.record_native_window_error(error);
    if renderer_startup::should_fallback(automatic, renderer, app_started, error) {
        diagnostics.record("renderer_fallback_requested");
        return GuiOutcome::RetryWithGlow;
    }
    show_native_startup_error(renderer, error, diagnostics, language);
    GuiOutcome::Finished(std::process::ExitCode::FAILURE)
}

/// UI 线程已退出后才启动兼容进程，不在旧事件循环中再次创建窗口。
fn finish_gui(
    outcome: GuiOutcome,
    diagnostics: &StartupDiagnostics,
    language: Language,
) -> std::process::ExitCode {
    let result = renderer_startup::finish_with(outcome, || {
        diagnostics.record("renderer_fallback_starting");
        let executable = std::env::current_exe()?;
        let mut child =
            renderer_startup::fallback_command(&executable, std::env::args_os().skip(1)).spawn()?;
        diagnostics.record_detail("renderer_fallback_child_pid", child.id());
        let status = child.wait()?;
        diagnostics.record_detail("renderer_fallback_exit", status);
        Ok(status)
    });
    match result {
        Ok(code) => code,
        Err(error) => {
            diagnostics.record_detail("renderer_fallback_process_error", &error);
            let message = Translator::new(language).text_with(
                "agent.startup.fallback_failed",
                &[("error", &error.to_string())],
            );
            let error = eframe::Error::AppCreation(Box::new(std::io::Error::other(message)));
            show_native_startup_error(eframe::Renderer::Glow, &error, diagnostics, language);
            std::process::ExitCode::FAILURE
        }
    }
}

/// 在独立 Windows UI 线程运行窗口，确保窗口 TLS 在线程退出时提前释放。
#[cfg(target_os = "windows")]
fn launch_gui(
    args: Args,
    diagnostics: &StartupDiagnostics,
    profile: ProductProfile,
    options: GuiOptions,
) -> std::process::ExitCode {
    let language = args.lang.unwrap_or_else(Language::detect_system);
    let thread_diagnostics = diagnostics.clone();
    let gui_thread = std::thread::Builder::new()
        .name("remoteops-agent-gui-ui".to_owned())
        .spawn(move || run_gui(args, &thread_diagnostics, profile, options));
    let Ok(gui_thread) = gui_thread else {
        diagnostics.record("ui_thread_spawn_failed");
        return std::process::ExitCode::FAILURE;
    };
    if let Ok(outcome) = gui_thread.join() {
        diagnostics.record("ui_thread_joined");
        finish_gui(outcome, diagnostics, language)
    } else {
        diagnostics.record("ui_thread_panicked");
        std::process::ExitCode::FAILURE
    }
}

/// 非 Windows 构建保持当前线程运行，避免改变其他平台的事件循环约束。
#[cfg(not(target_os = "windows"))]
fn launch_gui(
    args: Args,
    diagnostics: &StartupDiagnostics,
    profile: ProductProfile,
    options: GuiOptions,
) -> std::process::ExitCode {
    let language = args.lang.unwrap_or_else(Language::detect_system);
    let outcome = run_gui(args, diagnostics, profile, options);
    finish_gui(outcome, diagnostics, language)
}

/// Launch the default product through the same public host.
#[must_use = "将启动结果作为进程退出码返回"]
pub fn run_default() -> std::process::ExitCode {
    let profile = ProductProfile {
        version: env!("CARGO_PKG_VERSION").into(),
        ..ProductProfile::default()
    };
    run(profile, GuiOptions::remoteops())
}
/// 按启动参数运行同一产品的 GUI 或无图形控制台。
#[must_use = "将启动结果作为进程退出码返回"]
pub fn run(profile: ProductProfile, options: GuiOptions) -> std::process::ExitCode {
    let startup_translator = Translator::new(Language::detect_system());
    let command_line: Vec<_> = std::env::args_os().collect();
    let cli_requested = console_startup::console_requested(command_line.iter().cloned());
    if cli_requested && let Err(error) = remoteops_native_host::ensure_console() {
        eprintln!(
            "{}",
            startup_translator.text_with(
                "agent.startup.console_init_failed",
                &[("error", &error.to_string())],
            )
        );
        return std::process::ExitCode::FAILURE;
    }
    if let Err(error) = profile.validate() {
        eprintln!("{error}");
        return std::process::ExitCode::FAILURE;
    }
    let (command_line, action) = match remoteops_agent::split_test_key_args(command_line) {
        Ok(parsed) => parsed,
        Err(error) => return test_key_startup_error(cli_requested, &error.to_string()),
    };
    let mut args = match Args::parse_for(&profile, command_line) {
        Ok(args) => args,
        Err(error) => {
            if let Some(error) = error.downcast_ref::<clap::Error>() {
                let _ = error.print();
                return std::process::ExitCode::from(u8::try_from(error.exit_code()).unwrap_or(1));
            }
            return test_key_startup_error(cli_requested, &error.to_string());
        }
    };
    let startup_translator = Translator::new(args.lang.unwrap_or_else(Language::detect_system));
    match action {
        remoteops_agent::TestKeyAction::Normal => {}
        remoteops_agent::TestKeyAction::Use(fingerprint) => {
            if args.demo {
                return test_key_startup_error(
                    cli_requested,
                    &startup_translator.text("agent.startup.demo_no_test_key"),
                );
            }
            args.test_key_fingerprint = Some(fingerprint);
        }
        remoteops_agent::TestKeyAction::Generate => {
            let guid = remoteops_agent::generate_test_key();
            if args.cli {
                println!("{guid}");
                return std::process::ExitCode::SUCCESS;
            }
            #[cfg(windows)]
            return match remoteops_native_host::show_test_key_dialog(&guid) {
                Ok(()) => std::process::ExitCode::SUCCESS,
                Err(error) => test_key_startup_error(false, &error.to_string()),
            };
            #[cfg(not(windows))]
            return test_key_startup_error(
                false,
                &startup_translator.text("agent.startup.generate_guid_cli_only"),
            );
        }
    }
    let _ = DIAGNOSTIC_PRODUCT.set(profile.clone());
    install_panic_reporter();
    let diagnostics = StartupDiagnostics::start();
    diagnostics.record("panic_reporter_installed");
    let _ = rustls::crypto::ring::default_provider().install_default();
    diagnostics.record("rustls_provider_installed");
    diagnostics.record("arguments_parsed");
    if args.cli {
        diagnostics.record("console_mode_selected");
        return console_startup::run(&args, profile);
    }
    if let Some(icon) = options.icon_png
        && eframe::icon_data::from_png_bytes(icon).is_err()
    {
        eprintln!("Invalid product PNG icon");
        return std::process::ExitCode::FAILURE;
    }
    launch_gui(args, &diagnostics, profile, options)
}

fn test_key_startup_error(cli: bool, message: &str) -> std::process::ExitCode {
    #[cfg(windows)]
    if !cli {
        remoteops_native_host::show_startup_error(message);
        return std::process::ExitCode::FAILURE;
    }
    let _ = cli;
    eprintln!("{message}");
    std::process::ExitCode::FAILURE
}

impl RemoteOpsAgentApp {
    fn running_size(&self) -> Vec2 {
        self.options.running_size()
    }
    // 先由宿主校验连接代次，再向呈现扩展发送不可变事件。
    fn observe_extension_event(&mut self, event: &AgentEvent) {
        let Some(extension) = self.options.extension.as_mut() else {
            return;
        };
        match event {
            AgentEvent::ControllerCountChanged {
                active_connections: 0,
            } => extension.observe(&GuiEvent::Reset),
            AgentEvent::ControllerCountChanged { .. } => {
                extension.observe(&GuiEvent::ControllerConnected);
            }
            AgentEvent::OperationLog(log) if matches!(self.status, UiStatus::Controlled) => {
                extension.observe(&GuiEvent::OperationLog(log.clone()));
            }
            AgentEvent::OperationStateChanged { request_id, state }
                if matches!(self.status, UiStatus::Controlled) =>
            {
                extension.observe(&GuiEvent::OperationState {
                    request_id: *request_id,
                    state: *state,
                });
            }
            _ => {}
        }
    }
    fn snapshot(&self) -> GuiSnapshot {
        let phase = match self.status {
            UiStatus::Starting => ConnectionPhase::Starting,
            UiStatus::Connecting => ConnectionPhase::Connecting,
            UiStatus::Waiting => ConnectionPhase::Waiting,
            UiStatus::Controlled => ConnectionPhase::Controlled,
            UiStatus::Reconnecting(_) => ConnectionPhase::Reconnecting,
            UiStatus::Stopped => ConnectionPhase::Stopped,
            UiStatus::Failed(_) => ConnectionPhase::Failed,
        };
        let connected = matches!(
            phase,
            ConnectionPhase::Waiting | ConnectionPhase::Controlled
        );
        let effective_control = connected
            .then(|| self.current_control_state())
            .flatten()
            .map(|s| {
                let expired = s.expires_at.is_some_and(|t| t <= Utc::now());
                EffectiveControl {
                    mode: if expired {
                        ControllerControlMode::Expired
                    } else {
                        s.mode
                    },
                    source: if expired { None } else { s.source },
                    expires_at: s.expires_at,
                }
            });
        GuiSnapshot {
            phase,
            control_code: (connected
                && self
                    .pairing_code_expires_at
                    .is_some_and(|expires| expires > Utc::now()))
            .then(|| self.pairing_code.clone())
            .flatten(),
            effective_control,
            default_full_control: self.permission_control.default_full_control(),
            running_tasks: self.running_operations.len(),
            last_result: self.last_operation_result.map(|(state, _)| state),
            logs: self.operation_logs.iter().rev().take(64).cloned().collect(),
            request_pending: self.control_ui.pending.is_some(),
            error: self.control_ui.error.clone(),
            language: self.translator.language(),
        }
    }
    // 仅跳过呈现组件；扩展返回的动作仍统一交给宿主处理。
    fn render_region(
        &mut self,
        slot: ExtensionSlot,
        ui: &mut egui::Ui,
        render_default: impl FnOnce(&mut Self, &mut egui::Ui),
    ) {
        let mode = self
            .options
            .extension
            .as_ref()
            .map_or(ExtensionMode::Append, |extension| extension.mode(slot));
        if mode == ExtensionMode::Append {
            render_default(self, ui);
        }
        self.render_extension(slot, ui);
    }

    fn render_extension(&mut self, slot: ExtensionSlot, ui: &mut egui::Ui) {
        let snapshot = self.snapshot();
        let actions = self
            .options
            .extension
            .as_mut()
            .map_or_else(Vec::new, |e| e.render(slot, ui, &snapshot));
        for action in actions {
            match action {
                GuiAction::CopyControlCode => {
                    if let Some(code) = &snapshot.control_code {
                        ui.ctx().copy_text(code.clone());
                    }
                }
                GuiAction::OpenLogs => {
                    self.log_drawer_open = true;
                    self.log_unread = 0;
                }
                GuiAction::OpenPermissions => self.control_ui.open = true,
                GuiAction::SaveDefaultPreference(true) => {
                    self.control_ui.open = true;
                    self.control_ui.confirm_default = true;
                }
                GuiAction::SaveDefaultPreference(false) => self.save_default_control(false),
                GuiAction::RequestControl(ControllerControlMode::FullAccess) => {
                    self.control_ui.open = true;
                    self.control_ui.confirm_local = true;
                }
                GuiAction::RequestControl(mode) => self.request_local_control(mode),
                GuiAction::StopAssistance => self.show_stop_confirmation = true,
            }
        }
    }
}

fn diagnostic_identity() -> String {
    DIAGNOSTIC_PRODUCT.get().map_or_else(
        || format!("RemoteOps {}", env!("CARGO_PKG_VERSION")),
        |p| format!("{} {}", p.name, p.version),
    )
}

fn read_appearance<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Appearance>, D::Error> {
    Appearance::deserialize(d).map(Some)
}
#[allow(clippy::ref_option, clippy::trivially_copy_pass_by_ref)] // Serde's field serializer requires a borrowed Option.
fn write_appearance<S: serde::Serializer>(
    value: &Option<Appearance>,
    s: S,
) -> Result<S::Ok, S::Error> {
    value.unwrap_or_default().serialize(s)
}
fn apply_product_texts(
    translator: &mut Translator,
    profile: &ProductProfile,
    options: &GuiOptions,
) {
    let _ = translator.overlay_entries(std::collections::BTreeMap::from([(
        "app.agent_title".into(),
        profile.name.clone(),
    )]));
    if let Some(entries) = options.texts.get(&translator.language()) {
        let _ = translator.overlay_entries(entries.clone());
    }
}
#[derive(Clone, Debug, Serialize)]
pub struct BuildInfo {
    pub product_id: String,
    pub product_version: String,
    pub gui_version: &'static str,
    pub agent_version: &'static str,
    pub protocol_version: u16,
    pub source_commit: &'static str,
    pub source_dirty: &'static str,
}
#[must_use]
pub fn build_info(profile: &ProductProfile) -> BuildInfo {
    BuildInfo {
        product_id: profile.id.clone(),
        product_version: profile.version.clone(),
        gui_version: env!("CARGO_PKG_VERSION"),
        agent_version: remoteops_agent::VERSION,
        protocol_version: remoteops_protocol::PROTOCOL_VERSION,
        source_commit: env!("REMOTEOPS_SOURCE_COMMIT"),
        source_dirty: env!("REMOTEOPS_SOURCE_DIRTY"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_window_options_return_errors_from_dedicated_ui_thread() {
        let options = agent_native_options(default_renderer(), false);

        assert!(options.run_and_return);
        assert!(!options.persist_window);
        assert!(options.centered);
        assert_eq!(RUNNING_WINDOW_SIZE, Vec2::new(500.0, 375.0));
        assert_eq!(options.viewport.inner_size, Some(RUNNING_WINDOW_SIZE));
        assert_eq!(options.viewport.min_inner_size, Some(RUNNING_WINDOW_SIZE));
        assert_eq!(options.viewport.max_inner_size, Some(RUNNING_WINDOW_SIZE));
        assert_eq!(options.viewport.resizable, Some(false));
        assert_eq!(options.viewport.maximize_button, Some(false));
        let icon = options.viewport.icon.expect("原生窗口应显式加载品牌图标");
        assert_eq!((icon.width, icon.height), (256, 256));
        assert_ne!(icon.rgba.len(), 0);
        #[cfg(target_os = "windows")]
        assert!(options.event_loop_builder.is_some());
    }

    #[test]
    fn native_window_title_uses_localized_name_and_own_product_version() {
        for language in [Language::ZhCn, Language::EnUs] {
            let mut translator = Translator::new(language);
            let default_profile = ProductProfile {
                version: env!("CARGO_PKG_VERSION").into(),
                ..ProductProfile::default()
            };
            assert_eq!(
                agent_window_title(&translator, &default_profile),
                format!(
                    "{} v{}",
                    translator.text("app.agent_title"),
                    env!("CARGO_PKG_VERSION")
                )
            );
            let title = if language == Language::ZhCn {
                "示例远程协助"
            } else {
                "Example Remote Assistance"
            };
            translator
                .overlay_entries(std::collections::BTreeMap::from([(
                    "app.agent_title".into(),
                    title.into(),
                )]))
                .unwrap();
            let custom = ProductProfile {
                version: "9.8.7-preview.6".into(),
                ..ProductProfile::default()
            };
            assert_eq!(
                agent_window_title(&translator, &custom),
                format!("{title} v9.8.7-preview.6")
            );
            for version in ["", " ", "\t"] {
                let no_version = ProductProfile {
                    version: version.into(),
                    ..custom.clone()
                };
                assert_eq!(agent_window_title(&translator, &no_version), title);
            }
        }
    }

    #[test]
    fn language_switch_updates_native_title_and_keeps_product_version() {
        let ctx = egui::Context::default();
        let mut app = test_app();
        app.profile.version = "9.8.7-preview.6".into();
        app.options.texts = [
            (Language::ZhCn, "示例远程协助"),
            (Language::EnUs, "Example Remote Assistance"),
        ]
        .into_iter()
        .map(|(language, title)| {
            (
                language,
                std::collections::BTreeMap::from([("app.agent_title".into(), title.into())]),
            )
        })
        .collect();
        for (language, title) in [
            (Language::ZhCn, "示例远程协助"),
            (Language::EnUs, "Example Remote Assistance"),
            (Language::ZhCn, "示例远程协助"),
        ] {
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                app.set_language(language, ui.ctx());
            });
            assert_eq!(app.ui_language.get(), Some(target_ui_language(language)));
            let expected = format!("{title} v9.8.7-preview.6");
            assert!(output.viewport_output[&egui::ViewportId::ROOT].commands.iter().any(|command| matches!(command, ViewportCommand::Title(value) if value == &expected)));
        }
    }

    #[test]
    fn transfer_path_display_hides_windows_extended_prefix() {
        assert_eq!(
            display_transfer_path(Path::new(r"\\?\C:\Users\Field\RemoteOps\transfers")),
            r"C:\Users\Field\RemoteOps\transfers"
        );
        assert_eq!(
            display_transfer_path(Path::new(r"\\?\UNC\server\share\transfers")),
            r"\\server\share\transfers"
        );
    }

    fn collect_rendered_shapes<'a>(
        shape: &'a egui::Shape,
        texts: &mut Vec<&'a egui::epaint::TextShape>,
        rects: &mut Vec<&'a egui::epaint::RectShape>,
    ) {
        match shape {
            egui::Shape::Text(text) => texts.push(text),
            egui::Shape::Rect(rect) => rects.push(rect),
            egui::Shape::Vec(children) => {
                for child in children {
                    collect_rendered_shapes(child, texts, rects);
                }
            }
            _ => {}
        }
    }

    fn assert_pairing_code_copy_case(language: Language, controlled: bool, expired: bool) {
        let ctx = egui::Context::default();
        configure_fonts(&ctx);
        install_style(&ctx);
        let mut app = test_app();
        app.translator = Translator::new(language);
        app.status = if controlled {
            UiStatus::Controlled
        } else {
            UiStatus::Waiting
        };
        app.active_connections = usize::from(controlled);
        app.pairing_code = Some("482-915-307".into());
        app.pairing_code_expires_at = Some(if expired {
            Utc::now() - chrono::Duration::seconds(10)
        } else {
            Utc::now() + chrono::Duration::minutes(5)
        });
        let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, RUNNING_WINDOW_SIZE);
        let initial = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(viewport),
                ..Default::default()
            },
            |ui| {
                let content = app.render_main(ui);
                assert!(viewport.contains_rect(content));
            },
        );
        let mut texts = Vec::new();
        let mut rects = Vec::new();
        for clipped in &initial.shapes {
            collect_rendered_shapes(&clipped.shape, &mut texts, &mut rects);
        }
        assert!(
            texts
                .iter()
                .any(|text| text.galley.job.text == "482-915-307"),
            "应实际渲染分组控制码 ({language:?} controlled={controlled} expired={expired})"
        );
        if expired {
            let expired_label = app.translator.text("agent.pairing_code.expired");
            assert!(
                texts
                    .iter()
                    .any(|text| text.galley.job.text.contains(&expired_label)),
                "过期后应实际渲染过期提示 ({language:?} controlled={controlled})"
            );
        }
        let copy_target = if controlled {
            icons::COPY.to_owned()
        } else {
            app.translator.text("agent.action.copy")
        };
        let copy_text = texts
            .iter()
            .find(|text| text.galley.job.text.contains(&copy_target))
            .expect("应实际渲染复制控制码按钮");
        let copy_rect = egui::Rect::from_min_size(copy_text.pos, copy_text.galley.size());
        assert!(viewport.contains_rect(copy_rect));
        let click_pos = copy_rect.center();
        let mut copied_command = None;
        for pressed in [true, false] {
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(viewport),
                    events: vec![
                        egui::Event::PointerMoved(click_pos),
                        egui::Event::PointerButton {
                            pos: click_pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                },
                |ui| {
                    app.render_main(ui);
                },
            );
            for command in output.platform_output.commands {
                if let egui::OutputCommand::CopyText(text) = command {
                    copied_command = Some(text);
                }
            }
        }
        if expired {
            assert!(app.copied_until.is_none() && copied_command.is_none());
        } else {
            assert!(app.copied_until.is_some());
            assert_eq!(copied_command.as_deref(), Some("482-915-307"));
        }
    }

    #[test]
    fn pairing_code_copy_works_when_active_and_disables_when_expired() {
        for language in [Language::ZhCn, Language::EnUs] {
            for controlled in [false, true] {
                for expired in [false, true] {
                    assert_pairing_code_copy_case(language, controlled, expired);
                }
            }
        }
    }

    #[test]
    fn pairing_code_display_and_countdown_are_stable() {
        assert_eq!(display_pairing_code("482-915-307"), "482-915-307");
        assert_eq!(display_pairing_code("pending"), "pending");
        assert_eq!(display_pairing_code("a2cd3ef4g"), "A2C-D3E-F4G");
        assert_eq!(format_countdown(599), "09:59");
        assert_eq!(format_countdown(3_661), "1:01:01");

        let now = DateTime::parse_from_rfc3339("2026-08-25T10:00:00Z")
            .expect("测试时间应有效")
            .with_timezone(&Utc);
        let future = now + chrono::Duration::seconds(90);
        assert_eq!(pairing_code_remaining_seconds(&future, &now), Some(90));
        assert_eq!(pairing_code_remaining_seconds(&now, &now), None);
    }

    #[test]
    fn requested_close_waits_for_runtime_cleanup_even_without_stopped_event() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        let (release, wait) = mpsc::channel();
        app.worker = Some(std::thread::spawn(move || {
            wait.recv().unwrap();
        }));
        app.stop_and_close(&ctx);
        assert!(*app.shutdown.borrow());
        assert!(!app.allow_close);
        assert_eq!(
            app.shutdown_label().as_deref(),
            Some("正在停止并清理临时资源…")
        );
        app.set_language(Language::EnUs, &ctx);
        assert_eq!(
            app.shutdown_label().as_deref(),
            Some("Stopping and cleaning temporary resources…")
        );
        app.apply_event(AgentEvent::Stopped);
        assert!(!app.finish_shutdown_if_ready(&ctx));
        app.trust_sender
            .send(TrustBootstrapEvent::Failed("late event".into()))
            .unwrap();
        app.receive_trust_events();
        assert!(matches!(app.status, UiStatus::Stopped));
        release.send(()).unwrap();
        app.worker.take().unwrap().join().unwrap();
        assert!(app.finish_shutdown_if_ready(&ctx));
        assert!(app.allow_close);
        assert!(app.shutdown_label().is_none());
    }

    #[test]
    fn bounded_gui_subscription_coalesces_slow_consumer_cumulative_updates() {
        let mut app = test_app();
        app.apply_event(AgentEvent::ConnectionEpoch(7));
        let request_id = RequestId::new();
        for total in 1..=10_000 {
            let repetition = remoteops_agent::AgentOutputRepetition {
                record_id: 91,
                total,
            };
            for event in [
                AgentEvent::OperationLog(AgentOperationLog {
                    repetition: Some(repetition),
                    request_id: Some(request_id),
                    occurred_at: Utc::now(),
                    level: AgentLogLevel::Info,
                    message: if total == 1 {
                        "same".into()
                    } else {
                        format!("same × {total}")
                    },
                }),
                AgentEvent::OperationOutputUpdate {
                    request_id,
                    text: "same".into(),
                    repetition,
                },
            ] {
                app.event_sender.send(AgentEvent::ScopedOperation {
                    epoch: 7,
                    event: Box::new(event),
                });
            }
        }
        assert_eq!(app.events.dropped_log_lines(), 0);
        assert!(!app.receive_events());
        assert_eq!(app.operation_logs.len(), 1);
        assert_eq!(app.operation_logs[0].message, "same × 10000");
        assert_eq!(app.operation_logs[0].repetition.unwrap().total, 10_000);
        assert!(app.events.try_recv().is_err());
    }

    #[test]
    fn cumulative_serial_log_updates_keep_one_unread_record() {
        let mut logs = VecDeque::new();
        let mut unread = 0;
        for total in [1, 128, 10_000] {
            store_operation_log(
                &mut logs,
                AgentOperationLog {
                    repetition: Some(remoteops_agent::AgentOutputRepetition {
                        record_id: 9,
                        total,
                    }),
                    request_id: None,
                    occurred_at: Utc::now(),
                    level: AgentLogLevel::Info,
                    message: format!("same × {total}"),
                },
                false,
                &mut unread,
            );
        }
        assert_eq!(logs.len(), 1);
        assert_eq!(unread, 1);
        assert_eq!(logs[0].message, "same × 10000");
    }

    #[test]
    fn operation_log_view_is_bounded_and_tracks_unread() {
        let mut logs = VecDeque::new();
        let mut unread = 0;
        for index in 0..(MAX_OPERATION_LOGS + 3) {
            store_operation_log(
                &mut logs,
                AgentOperationLog {
                    repetition: None,
                    request_id: None,
                    occurred_at: Utc::now(),
                    level: AgentLogLevel::Info,
                    message: index.to_string(),
                },
                false,
                &mut unread,
            );
        }
        assert_eq!(logs.len(), MAX_OPERATION_LOGS);
        assert_eq!(unread, MAX_OPERATION_LOGS + 3);
        assert_eq!(logs.front().map(|log| log.message.as_str()), Some("3"));
        store_operation_log(
            &mut logs,
            AgentOperationLog {
                repetition: None,
                request_id: None,
                occurred_at: Utc::now(),
                level: AgentLogLevel::Success,
                message: "drawer-open".to_owned(),
            },
            true,
            &mut unread,
        );
        assert_eq!(unread, MAX_OPERATION_LOGS + 3);
    }

    #[test]
    fn log_filter_matches_only_requested_level() {
        assert!(LogFilter::All.matches(AgentLogLevel::Info));
        assert!(LogFilter::Running.matches(AgentLogLevel::Running));
        assert!(!LogFilter::Running.matches(AgentLogLevel::Success));
        assert!(LogFilter::Error.matches(AgentLogLevel::Error));
    }

    #[test]
    fn lower_section_groups_use_explicit_centering_padding() {
        assert!((centered_left_padding(440.0, 320.0) - 60.0).abs() < f32::EPSILON);
        assert!((centered_left_padding(212.0, 116.0) - 48.0).abs() < f32::EPSILON);
        assert!(centered_left_padding(100.0, 116.0).abs() < f32::EPSILON);
    }

    #[test]
    fn setup_window_starts_centered_with_setup_dimensions() {
        let options = agent_native_options(default_renderer(), true);

        assert!(options.centered);
        assert_eq!(options.viewport.inner_size, Some(SETUP_WINDOW_SIZE));
        assert_eq!(options.viewport.min_inner_size, Some(SETUP_WINDOW_SIZE));
        assert_eq!(options.viewport.max_inner_size, Some(SETUP_WINDOW_SIZE));
        assert_eq!(options.viewport.resizable, Some(false));
        assert_eq!(options.viewport.maximize_button, Some(false));
    }

    #[test]
    fn centered_window_position_uses_stable_outer_size() {
        let monitor = Vec2::new(2_560.0, 1_440.0);
        let outer = Vec2::new(656.0, 499.0);

        assert!(window_size_is_stable(outer, Vec2::new(656.5, 498.5)));
        assert!(!window_size_is_stable(Vec2::new(716.0, 739.0), outer));
        assert_eq!(
            centered_window_position(monitor, outer),
            egui::pos2(952.0, 470.5)
        );
    }

    #[test]
    fn default_and_explicit_renderer_sources_preserve_user_choice() {
        let profile = ProductProfile {
            env_prefix: format!("RENDERER_PARSE_{}", std::process::id()),
            ..ProductProfile::default()
        };
        let default = Args::parse_for(&profile, ["agent"]).expect("默认参数");
        assert_eq!(default.renderer, default_renderer());
        assert_eq!(default.automatic_renderer, cfg!(target_os = "windows"));
        for renderer in ["wgpu", "glow"] {
            let explicit =
                Args::parse_for(&profile, ["agent", "--renderer", renderer]).expect("显式参数");
            assert!(!explicit.automatic_renderer);
        }
        let command = renderer_startup::fallback_command(Path::new("agent"), std::iter::empty());
        let args = std::iter::once(std::ffi::OsString::from("agent"))
            .chain(command.get_args().map(std::ffi::OsStr::to_os_string));
        let child = Args::parse_for(&profile, args).expect("兼容子进程参数");
        assert_eq!(child.renderer, eframe::Renderer::Glow);
        assert!(!child.automatic_renderer);
    }

    #[test]
    fn renderer_environment_source_disables_auto_fallback() {
        for renderer in ["wgpu", "glow"] {
            let result = std::process::Command::new(std::env::current_exe().expect("测试程序"))
                .args([
                    "--exact",
                    "tests::renderer_environment_source_child",
                    "--nocapture",
                ])
                .env("REMOTEOPS_RENDERER_SOURCE_CHILD", renderer)
                .env("RENDERER_SOURCE_TEST_RENDERER", renderer)
                .output()
                .expect("隔离测试产品环境变量");
            assert!(result.status.success());
            assert!(
                String::from_utf8_lossy(&result.stdout)
                    .contains(&format!("renderer_selection_verified:{renderer}"))
            );
        }
    }

    #[test]
    fn renderer_environment_source_child() {
        let Ok(renderer) = std::env::var("REMOTEOPS_RENDERER_SOURCE_CHILD") else {
            return;
        };
        let profile = ProductProfile {
            env_prefix: "RENDERER_SOURCE_TEST".into(),
            ..ProductProfile::default()
        };
        let args = Args::parse_for(&profile, ["agent"]).expect("产品环境渲染器");
        assert_eq!(args.renderer.to_string(), renderer);
        assert!(!args.automatic_renderer);
        println!("renderer_selection_verified:{renderer}");
    }

    #[test]
    fn windows_defaults_to_wgpu_and_glow_remains_selectable() {
        if cfg!(target_os = "windows") {
            assert_eq!(default_renderer(), eframe::Renderer::Wgpu);
            let options = agent_native_options(default_renderer(), false);
            assert_eq!(
                options.wgpu_options.surface,
                eframe::egui_wgpu::SurfaceConfig::LOW_LATENCY
            );
        }
        assert_eq!(
            Args::try_parse_from(["remoteops-agent-gui", "--renderer", "glow"])
                .expect("glow 应保持为可选诊断渲染器")
                .renderer,
            eframe::Renderer::Glow
        );
    }

    #[test]
    fn native_window_error_report_keeps_display_and_debug_details() {
        let error =
            eframe::Error::AppCreation(Box::new(std::io::Error::other("native-window-test")));

        let report = format_native_window_error(&error);

        assert!(report.contains("error_display: app creation error: native-window-test"));
        assert!(report.contains("error_debug: AppCreation"));
    }

    #[test]
    fn explicit_missing_config_opens_setup_with_clear_error() {
        let missing = std::env::temp_dir().join(format!(
            "remoteops-missing-agent-config-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&missing);
        let args = Args::try_parse_from([
            "remoteops-agent-gui".into(),
            "--config".into(),
            missing.clone().into_os_string(),
        ])
        .expect("显式配置参数应可解析");
        let StartupState::Setup(setup) = args.into_startup() else {
            panic!("不存在的显式配置应进入首次设置界面");
        };
        assert_eq!(setup.config_path, missing);
        assert!(setup.explicit_config);
        assert!(
            setup
                .error
                .as_deref()
                .is_some_and(|error| error.contains("配置文件不存在"))
        );
    }

    #[test]
    fn setup_error_message_shortens_missing_config_and_flattens_lines() {
        let zh = Translator::new(Language::ZhCn);
        let en = Translator::new(Language::EnUs);
        assert_eq!(
            setup_error_message(
                "Agent 配置文件不存在：D:\\remoteops\\agent-config.json",
                &zh
            ),
            "Agent 配置文件不存在，请确认上方路径后重试。"
        );
        assert_eq!(
            setup_error_message(
                "Agent 配置文件不存在：D:\\remoteops\\agent-config.json",
                &en
            ),
            "Agent configuration file not found. Verify the path above and try again."
        );
        assert_eq!(setup_error_message("第一行\n第二行", &zh), "第一行 第二行");
    }

    #[test]
    fn executable_logs_directory_has_highest_priority() {
        let executable = std::env::current_exe().expect("测试进程应有可执行文件路径");
        let expected = executable
            .parent()
            .expect("测试进程路径应有父目录")
            .join("logs");

        assert_eq!(diagnostic_directories().first(), Some(&expected));
    }

    #[test]
    fn setup_form_builds_valid_config_and_infers_server_name() {
        let mut setup = AgentSetupForm::new(
            AgentConfig::default(),
            PathBuf::from("agent-config.json"),
            false,
            None,
        );
        setup.relay = " relay.example.com:7443 ".to_owned();

        let config = setup.build_config().expect("首次设置应生成有效配置");

        assert_eq!(config.relay, "relay.example.com:7443");
        assert_eq!(config.server_name, "relay.example.com");
        assert_eq!(config.retry_seconds, AgentConfig::default().retry_seconds);
    }

    #[test]
    fn configured_full_access_is_shared_with_agent_runtime() {
        let owner_id = remoteops_domain::ControllerOwnerId::new();
        let mut config = AgentConfig::default();
        config.session_full_access_owners.insert(owner_id);

        let permission_control = AgentPermissionControl::from_config(&config);

        assert_eq!(
            permission_control.permission_mode(),
            remoteops_domain::PermissionMode::FullAccess
        );
    }

    #[test]
    fn failed_default_save_does_not_enable_runtime_preference() {
        let mut app = test_app();
        app.control_ui.config = Some(AgentConfig::default());
        app.config_path = std::env::temp_dir(); // replacing a directory must fail on every platform
        app.save_default_control(true);
        assert!(app.control_ui.error.is_some());
        assert!(!app.permission_control.default_full_control());
        assert!(!app.control_ui.config.as_ref().unwrap().default_full_control);
    }
    #[test]
    fn late_task_epoch_cannot_restore_old_animation() {
        let mut app = test_app();
        app.apply_event(AgentEvent::ConnectionEpoch(1));
        app.apply_event(AgentEvent::Reconnecting {
            message: "offline".into(),
            retry_seconds: 1,
        });
        app.status = UiStatus::Controlled;
        app.apply_event(AgentEvent::ConnectionEpoch(2));
        app.apply_event(AgentEvent::ControllerCountChanged {
            active_connections: 1,
        });
        app.apply_event(AgentEvent::ScopedOperation {
            epoch: 1,
            event: Box::new(AgentEvent::OperationStateChanged {
                request_id: RequestId::new(),
                state: AgentOperationState::Running,
            }),
        });
        assert!(app.running_operations.is_empty());
        assert_eq!(app.activity.running_count(), 0);
    }
    #[test]
    fn activity_product_renders_in_both_languages_and_themes() {
        for language in [Language::ZhCn, Language::EnUs] {
            for appearance in [Appearance::Light, Appearance::Dark] {
                let ctx = egui::Context::default();
                configure_fonts(&ctx);
                install_style(&ctx);
                appearance.apply(&ctx);
                let mut app = test_app();
                app.options.activity = true;
                app.translator = Translator::new(language);
                let output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            app.running_size(),
                        )),
                        ..Default::default()
                    },
                    |ui| {
                        app.render_main(ui);
                    },
                );
                assert_ne!(output.shapes, [] as [eframe::epaint::ClippedShape; 0]);
            }
        }
    }

    struct RegionExtension(ExtensionMode);

    impl GuiExtension for RegionExtension {
        fn mode(&self, _slot: ExtensionSlot) -> ExtensionMode {
            self.0
        }

        fn render(
            &mut self,
            _slot: ExtensionSlot,
            ui: &mut egui::Ui,
            _state: &GuiSnapshot,
        ) -> Vec<GuiAction> {
            ui.label("custom-region");
            vec![GuiAction::OpenLogs]
        }
    }

    #[test]
    fn region_replacement_keeps_host_actions_and_append_keeps_default_content() {
        for slot in [
            ExtensionSlot::Header,
            ExtensionSlot::ConnectionHint,
            ExtensionSlot::Activity,
        ] {
            for mode in [ExtensionMode::Append, ExtensionMode::Replace] {
                let ctx = egui::Context::default();
                let mut app = test_app();
                app.options.extension = Some(Box::new(RegionExtension(mode)));
                let mut default_rendered = false;
                let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    app.render_region(slot, ui, |_, ui| {
                        default_rendered = true;
                        ui.label("default-region");
                    });
                });
                assert_eq!(default_rendered, mode == ExtensionMode::Append);
                assert!(app.log_drawer_open);
                let texts: Vec<_> = output
                    .shapes
                    .iter()
                    .filter_map(|shape| {
                        if let egui::Shape::Text(text) = &shape.shape {
                            Some(text.galley.job.text.as_str())
                        } else {
                            None
                        }
                    })
                    .collect();
                assert!(texts.contains(&"custom-region"));
                assert_eq!(
                    texts.contains(&"default-region"),
                    mode == ExtensionMode::Append
                );
            }
        }
    }

    struct SingleRegionExtension(ExtensionSlot);

    impl GuiExtension for SingleRegionExtension {
        fn mode(&self, slot: ExtensionSlot) -> ExtensionMode {
            if slot == self.0 {
                ExtensionMode::Replace
            } else {
                ExtensionMode::Append
            }
        }

        fn render(
            &mut self,
            slot: ExtensionSlot,
            ui: &mut egui::Ui,
            _state: &GuiSnapshot,
        ) -> Vec<GuiAction> {
            if slot == self.0 {
                ui.label("custom-region");
                vec![GuiAction::OpenLogs]
            } else {
                Vec::new()
            }
        }
    }

    #[test]
    fn replacing_one_main_region_keeps_other_regions_and_stop_action() {
        for replaced in [
            ExtensionSlot::Header,
            ExtensionSlot::ConnectionHint,
            ExtensionSlot::Activity,
        ] {
            let ctx = egui::Context::default();
            configure_fonts(&ctx);
            install_style(&ctx);
            let mut app = test_app();
            app.status = UiStatus::Controlled;
            app.options.extension = Some(Box::new(SingleRegionExtension(replaced)));
            let markers = [
                (ExtensionSlot::Header, app.connection_heading()),
                (
                    ExtensionSlot::ConnectionHint,
                    app.translator.text("agent.pairing_code"),
                ),
                (ExtensionSlot::Activity, app.operation_status_label()),
            ];
            let stop = app.translator.text("agent.action.stop_remote");
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        app.running_size(),
                    )),
                    ..Default::default()
                },
                |ui| {
                    app.render_main(ui);
                },
            );
            let texts: Vec<_> = output
                .shapes
                .iter()
                .filter_map(|shape| {
                    if let egui::Shape::Text(text) = &shape.shape {
                        Some(text.galley.job.text.as_str())
                    } else {
                        None
                    }
                })
                .collect();
            assert!(texts.contains(&"custom-region"));
            for (slot, marker) in markers {
                assert_eq!(
                    texts.contains(&marker.as_str()),
                    slot != replaced,
                    "{slot:?}"
                );
            }
            assert!(texts.iter().any(|text| text.contains(&stop)));
            assert!(app.log_drawer_open);
        }
    }

    #[test]
    fn explicit_identity_path_is_isolated_by_product_and_endpoint() {
        let directory =
            std::env::temp_dir().join(format!("remoteops-identity-test-{}", RequestId::new()));
        std::fs::create_dir(&directory).unwrap();
        let config_path = directory.join("config.json");
        std::fs::write(&config_path, "{}").unwrap();
        let base = directory.join("identity.json");
        for legacy_remoteops_paths in [false, true] {
            let mut profile = ProductProfile {
                id: "identity-test".into(),
                legacy_remoteops_paths,
                ..ProductProfile::default()
            };
            let resolve = |profile: &ProductProfile, relay: &str| {
                resolve_config(
                    profile,
                    vec![
                        std::ffi::OsString::from("identity-test"),
                        "--config".into(),
                        config_path.as_os_str().to_owned(),
                        "--relay".into(),
                        relay.into(),
                        "--state-file".into(),
                        base.as_os_str().to_owned(),
                    ],
                )
                .unwrap()
            };
            let first = resolve(&profile, "first.invalid:7443");
            let second = resolve(&profile, "second.invalid:7443");
            assert_ne!(first.state_file, base);
            assert_ne!(first.state_file, second.state_file);
            assert_eq!(
                first.state_file,
                resolve(&profile, "first.invalid:7443").state_file
            );
            first.save_file(&config_path).unwrap();
            assert_eq!(
                first.state_file,
                resolve(&profile, "first.invalid:7443").state_file
            );
            second.save_file(&config_path).unwrap();
            assert_eq!(
                second.state_file,
                resolve(&profile, "second.invalid:7443").state_file
            );
            profile.id = "another-product".into();
            assert_ne!(
                first.state_file,
                resolve(&profile, "first.invalid:7443").state_file
            );
        }
        std::fs::remove_file(config_path).unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    fn test_app() -> RemoteOpsAgentApp {
        let (event_sender, events) = bounded_agent_events(1024);
        let (trust_sender, trust_events) = mpsc::channel();
        let (shutdown, _receiver) = watch::channel(false);
        RemoteOpsAgentApp {
            profile: ProductProfile::default(),
            options: GuiOptions::remoteops(),
            test_key_fingerprint: None,
            activity: activity::ActivityModel::default(),
            event_epoch: None,
            logo: None,
            diagnostics: StartupDiagnostics { path: None },
            event_sender,
            events,
            reported_dropped: 0,
            trust_sender,
            trust_events,
            shutdown,
            worker: None,
            trust_worker: None,
            setup: None,
            config_path: PathBuf::from("agent-config.json"),
            explicit_config: false,
            certificate_confirmation: None,
            status: UiStatus::Waiting,
            agent_instance_id: None,
            relay: "relay.example.com:7443".to_owned(),
            transfer_root: None,
            capabilities: CapabilitySet::default(),
            pairing_code: None,
            pairing_code_expires_at: None,
            latest_update: None,
            active_connections: 1,
            controller_bindings: Vec::new(),
            operation_logs: VecDeque::new(),
            running_operations: BTreeSet::new(),
            last_operation_result: None,
            log_drawer_open: false,
            log_filter: LogFilter::All,
            log_unread: 0,
            permission_control: AgentPermissionControl::default(),
            control_ui: ControlUi::default(),
            ui_language: remoteops_agent::AgentUiLanguage::default(),
            elevated: Some(true),
            translator: Translator::new(remoteops_i18n::Language::ZhCn),
            appearance: Appearance::default(),
            language_file: None,
            show_stop_confirmation: false,
            show_advanced_settings: false,
            resource_settings: ResourceSettings::default(),
            transfer_root_open_error: None,
            allow_close: false,
            copied_until: None,
            layout_is_setup: None,
            window_centering: WindowCenteringState::default(),
            native_hwnd: None,
            applied_titlebar_dark: None,
            titlebar_sync_failures: (None, 0),
        }
    }

    #[test]
    fn visual_probe_diagnostic_is_persisted_without_credentials() {
        let path = std::env::temp_dir().join(format!(
            "remoteops-visual-diagnostic-{}.log",
            RequestId::new()
        ));
        std::fs::write(&path, "").unwrap();
        let mut app = test_app();
        app.diagnostics = StartupDiagnostics {
            path: Some(path.clone()),
        };
        app.apply_event(AgentEvent::OperationLog(AgentOperationLog {
            repetition: None,
            request_id: None,
            occurred_at: Utc::now(),
            level: AgentLogLevel::Info,
            message: "图形探测：code=visual_probe_timeout elapsed_ms=35000 Authorization: Bearer diagnostic-test-secret".into(),
        }));
        let log = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(log.contains("visual_probe: code=visual_probe_timeout elapsed_ms=35000"));
        assert!(!log.contains("diagnostic-test-secret"));
    }

    #[test]
    fn operation_status_tracks_concurrency_without_treating_stderr_as_completion() {
        let mut app = test_app();
        app.status = UiStatus::Controlled;
        let first = RequestId::new();
        let second = RequestId::new();
        for request_id in [first, first, second] {
            app.apply_event(AgentEvent::OperationStateChanged {
                request_id,
                state: AgentOperationState::Running,
            });
        }
        assert_eq!(app.running_operations.len(), 2);
        app.apply_event(AgentEvent::OperationLog(AgentOperationLog {
            repetition: None,
            request_id: Some(first),
            occurred_at: Utc::now(),
            level: AgentLogLevel::Error,
            message: "stderr 输出，操作尚未结束".into(),
        }));
        assert_eq!(app.running_operations.len(), 2);
        assert!(app.last_operation_result.is_none());
        app.apply_event(AgentEvent::OperationStateChanged {
            request_id: first,
            state: AgentOperationState::Failed,
        });
        assert_eq!(app.operation_status_label(), "正在执行操作（1 项）");
        app.operation_logs.clear();
        assert_eq!(app.running_operations.len(), 1);
        app.apply_event(AgentEvent::OperationStateChanged {
            request_id: second,
            state: AgentOperationState::Succeeded,
        });
        assert_eq!(app.operation_status_label(), "系统就绪，等待操作");
        assert!(app.operation_result_label().ends_with("最近操作执行成功"));
    }

    #[test]
    fn disconnect_clears_operation_state_and_ignores_late_completions() {
        for disconnected in [
            AgentEvent::ControllerCountChanged {
                active_connections: 0,
            },
            AgentEvent::Reconnecting {
                message: "断线".into(),
                retry_seconds: 1,
            },
            AgentEvent::Stopped,
            AgentEvent::Failed {
                message: "无法连接".into(),
            },
        ] {
            let mut app = test_app();
            app.status = UiStatus::Controlled;
            let request_id = RequestId::new();
            app.apply_event(AgentEvent::OperationStateChanged {
                request_id,
                state: AgentOperationState::Running,
            });
            app.apply_event(AgentEvent::ControllerCountChanged {
                active_connections: 1,
            });
            assert_eq!(app.running_operations.len(), 1);
            app.apply_event(disconnected);
            app.apply_event(AgentEvent::OperationStateChanged {
                request_id,
                state: AgentOperationState::Failed,
            });
            assert!(app.running_operations.is_empty());
            assert!(app.last_operation_result.is_none());
        }
    }

    struct CompactActivity;
    impl GuiExtension for CompactActivity {
        fn mode(&self, slot: ExtensionSlot) -> ExtensionMode {
            if slot == ExtensionSlot::Activity {
                ExtensionMode::Replace
            } else {
                ExtensionMode::Append
            }
        }
        fn render(
            &mut self,
            slot: ExtensionSlot,
            ui: &mut egui::Ui,
            _: &GuiSnapshot,
        ) -> Vec<GuiAction> {
            if slot == ExtensionSlot::Activity {
                let (rect, _) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), 86.0),
                    egui::Sense::hover(),
                );
                assert!(rect.top() < 230.0, "紧凑活动区不能推到窗口底部：{rect:?}");
                for row in 0_u16..4 {
                    ui.painter().text(
                        rect.left_top() + egui::vec2(0.0, 10.0 + f32::from(row) * 19.0),
                        egui::Align2::LEFT_TOP,
                        "15:37:54 activity",
                        egui::FontId::proportional(11.5),
                        ui.visuals().text_color(),
                    );
                }
            }
            Vec::new()
        }
    }

    #[test]
    fn compact_product_layout_matches_original_window_and_keeps_all_actions_visible() {
        for language in [Language::ZhCn, Language::EnUs] {
            for appearance in [Appearance::Light, Appearance::Dark] {
                for controlled in [false, true] {
                    for pixels_per_point in [1.0, 1.25, 1.5] {
                        let ctx = egui::Context::default();
                        configure_fonts(&ctx);
                        install_style(&ctx);
                        appearance.apply(&ctx);
                        let mut app = test_app();
                        app.options.layout = GuiLayout::Compact;
                        app.options.extension = Some(Box::new(CompactActivity));
                        app.translator = Translator::new(language);
                        app.status = if controlled {
                            UiStatus::Controlled
                        } else {
                            UiStatus::Waiting
                        };
                        app.active_connections = usize::from(controlled);
                        app.pairing_code = Some("482-915-307".into());
                        if controlled {
                            app.controller_bindings = vec![demo_controller_binding()];
                        }
                        assert_eq!(app.running_size(), egui::vec2(500.0, 375.0));
                        let viewport =
                            egui::Rect::from_min_size(egui::Pos2::ZERO, app.running_size());
                        let mut input = egui::RawInput {
                            screen_rect: Some(viewport),
                            ..Default::default()
                        };
                        input
                            .viewports
                            .get_mut(&egui::ViewportId::ROOT)
                            .unwrap()
                            .native_pixels_per_point = Some(pixels_per_point);
                        let action = app.translator.text(if controlled {
                            "agent.action.stop_remote"
                        } else {
                            "agent.action.exit_agent"
                        });
                        let output = ctx.run_ui(input, |ui| {
                            let content = app.render_main(ui);
                            assert!(viewport.contains_rect(content), "{language:?} {appearance:?} {controlled} {pixels_per_point}: {content:?}");
                        });
                        let text = output
                            .shapes
                            .iter()
                            .find_map(|shape| match &shape.shape {
                                egui::Shape::Text(text)
                                    if text.galley.job.text.contains(&action) =>
                                {
                                    Some(text)
                                }
                                _ => None,
                            })
                            .expect("紧凑界面仍应绘制停止或退出按钮");
                        assert!(viewport.contains_rect(egui::Rect::from_min_size(
                            text.pos,
                            text.galley.size()
                        )));
                    }
                }
            }
        }
    }

    struct EventObserver(std::sync::Arc<std::sync::Mutex<Vec<GuiEvent>>>);
    impl GuiExtension for EventObserver {
        fn observe(&mut self, event: &GuiEvent) {
            self.0.lock().unwrap().push(event.clone());
        }
        fn render(
            &mut self,
            _: ExtensionSlot,
            _: &mut egui::Ui,
            _: &GuiSnapshot,
        ) -> Vec<GuiAction> {
            Vec::new()
        }
    }

    #[test]
    fn presentation_events_reject_stale_epochs_and_reset_on_disconnect() {
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut app = test_app();
        app.options.extension = Some(Box::new(EventObserver(events.clone())));
        app.status = UiStatus::Controlled;
        app.apply_event(AgentEvent::ConnectionEpoch(7));
        let request_id = RequestId::new();
        for epoch in [6, 7] {
            app.apply_event(AgentEvent::ScopedOperation {
                epoch,
                event: Box::new(AgentEvent::OperationStateChanged {
                    request_id,
                    state: AgentOperationState::Running,
                }),
            });
        }
        assert_eq!(events.lock().unwrap().len(), 1);
        assert!(matches!(
            events.lock().unwrap()[0],
            GuiEvent::OperationState {
                state: AgentOperationState::Running,
                ..
            }
        ));
        app.apply_event(AgentEvent::Connecting);
        assert!(matches!(
            events.lock().unwrap().last().unwrap(),
            GuiEvent::Reset
        ));
        let count = events.lock().unwrap().len();
        app.apply_event(AgentEvent::ScopedOperation {
            epoch: 7,
            event: Box::new(AgentEvent::OperationStateChanged {
                request_id,
                state: AgentOperationState::Succeeded,
            }),
        });
        app.apply_event(AgentEvent::OperationStateChanged {
            request_id,
            state: AgentOperationState::Succeeded,
        });
        assert_eq!(events.lock().unwrap().len(), count);
        app.status = UiStatus::Waiting;
        app.apply_event(AgentEvent::ControllerCountChanged {
            active_connections: 1,
        });
        assert!(matches!(
            events.lock().unwrap().last().unwrap(),
            GuiEvent::ControllerConnected
        ));
        app.apply_event(AgentEvent::ControllerCountChanged {
            active_connections: 0,
        });
        assert!(matches!(
            events.lock().unwrap().last().unwrap(),
            GuiEvent::Reset
        ));
    }

    #[test]
    fn product_activity_layout_keeps_stop_action_inside_fixed_window() {
        for language in [Language::ZhCn, Language::EnUs] {
            for appearance in [Appearance::Light, Appearance::Dark] {
                for pixels_per_point in [1.0, 1.25, 1.5] {
                    let ctx = egui::Context::default();
                    configure_fonts(&ctx);
                    install_style(&ctx);
                    appearance.apply(&ctx);
                    let mut app = test_app();
                    app.options.activity = true;
                    app.translator = Translator::new(language);
                    app.status = UiStatus::Controlled;
                    app.pairing_code = Some("482-915-307".into());
                    app.controller_bindings = vec![demo_controller_binding()];
                    app.apply_event(AgentEvent::ControllerCountChanged {
                        active_connections: 1,
                    });
                    app.apply_event(AgentEvent::OperationStateChanged {
                        request_id: RequestId::new(),
                        state: AgentOperationState::Running,
                    });
                    for index in 0..8 {
                        app.apply_event(AgentEvent::OperationLog(AgentOperationLog {
                            repetition: None,
                            request_id: None,
                            occurred_at: Utc::now(),
                            level: AgentLogLevel::Info,
                            message: format!("actual output row {index}"),
                        }));
                    }
                    let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, app.running_size());
                    let mut input = egui::RawInput {
                        screen_rect: Some(viewport),
                        ..Default::default()
                    };
                    input
                        .viewports
                        .get_mut(&egui::ViewportId::ROOT)
                        .unwrap()
                        .native_pixels_per_point = Some(pixels_per_point);
                    let stop = app.translator.text("agent.action.stop_remote");
                    let output = ctx.run_ui(input, |ui| {
                        let content = app.render_main(ui);
                        assert!(
                            viewport.contains_rect(content),
                            "{language:?} {appearance:?} {pixels_per_point}: {content:?}"
                        );
                    });
                    let text = output
                        .shapes
                        .iter()
                        .find_map(|shape| match &shape.shape {
                            egui::Shape::Text(text) if text.galley.job.text.contains(&stop) => {
                                Some(text)
                            }
                            _ => None,
                        })
                        .expect("启用活动区域后仍应绘制停止协助按钮");
                    assert!(
                        viewport
                            .contains_rect(egui::Rect::from_min_size(text.pos, text.galley.size()))
                    );
                }
            }
        }
    }

    #[test]
    fn operation_status_layout_fits_window_for_all_states_and_languages() {
        for language in [Language::ZhCn, Language::EnUs] {
            for appearance in [Appearance::Light, Appearance::Dark] {
                for pixels_per_point in [1.0, 1.25, 1.5] {
                    for state in [
                        None,
                        Some(AgentOperationState::Running),
                        Some(AgentOperationState::Succeeded),
                        Some(AgentOperationState::Failed),
                    ] {
                        let ctx = egui::Context::default();
                        configure_fonts(&ctx);
                        install_style(&ctx);
                        appearance.apply(&ctx);
                        let mut app = test_app();
                        app.translator = Translator::new(language);
                        app.status = UiStatus::Controlled;
                        app.pairing_code = Some("482-915-307".into());
                        app.controller_bindings = vec![demo_controller_binding()];
                        if let Some(state) = state {
                            app.apply_event(AgentEvent::OperationStateChanged {
                                request_id: RequestId::new(),
                                state,
                            });
                        }
                        let expected = app.operation_status_label();
                        let viewport =
                            egui::Rect::from_min_size(egui::Pos2::ZERO, RUNNING_WINDOW_SIZE);
                        let mut input = egui::RawInput {
                            screen_rect: Some(viewport),
                            ..Default::default()
                        };
                        input
                            .viewports
                            .get_mut(&egui::ViewportId::ROOT)
                            .unwrap()
                            .native_pixels_per_point = Some(pixels_per_point);
                        let output = ctx.run_ui(
                            input,
                            |ui| {
                                let content = app.render_main(ui);
                                assert!(viewport.contains_rect(content), "{language:?} {appearance:?} {pixels_per_point} {state:?}: {content:?}");
                            },
                        );
                        let status_text = output
                            .shapes
                            .iter()
                            .find_map(|shape| match &shape.shape {
                                egui::Shape::Text(text) if text.galley.job.text == expected => {
                                    Some(text)
                                }
                                _ => None,
                            })
                            .expect("应实际绘制操作状态");
                        assert!(viewport.contains_rect(egui::Rect::from_min_size(
                            status_text.pos,
                            status_text.galley.size()
                        )));
                        assert!(status_text.pos.x < 50.0, "操作状态应靠左对齐");
                        assert!(
                            !status_text.galley.elided,
                            "默认状态文案不应截断：{expected}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn clicking_operation_status_text_opens_logs_and_clears_unread() {
        let ctx = egui::Context::default();
        configure_fonts(&ctx);
        install_style(&ctx);
        let mut app = test_app();
        app.status = UiStatus::Controlled;
        app.log_unread = 3;
        let position = egui::pos2(45.0, 12.0);
        let _ = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    RUNNING_WINDOW_SIZE,
                )),
                ..Default::default()
            },
            |ui| app.render_operation_status(ui),
        );
        for pressed in [true, false] {
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        RUNNING_WINDOW_SIZE,
                    )),
                    events: vec![
                        egui::Event::PointerMoved(position),
                        egui::Event::PointerButton {
                            pos: position,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                },
                |ui| app.render_operation_status(ui),
            );
        }
        assert!(app.log_drawer_open);
        assert_eq!(app.log_unread, 0);
    }

    #[test]
    fn connection_details_with_capabilities_fit_both_languages() {
        for language in [Language::ZhCn, Language::EnUs] {
            let ctx = egui::Context::default();
            configure_fonts(&ctx);
            install_style(&ctx);
            let mut app = test_app();
            app.translator = Translator::new(language);
            app.show_advanced_settings = true;
            let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, RUNNING_WINDOW_SIZE);
            let mut last_output = None;
            for _ in 0..2 {
                last_output = Some(ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(viewport),
                        ..Default::default()
                    },
                    |ui| {
                        app.render_main(ui);
                        app.render_advanced_settings(&ctx);
                    },
                ));
            }
            let output = last_output.expect("connection details should render");
            let title = app.translator.text("agent.action.advanced_settings");
            let mut found_title = false;
            let mut found_relay = false;
            for shape in &output.shapes {
                if let egui::Shape::Text(text) = &shape.shape {
                    if text.galley.job.text == title {
                        found_title = true;
                    }
                    if text.galley.job.text.contains(&app.relay) {
                        found_relay = true;
                    }
                    assert!(
                        viewport
                            .contains_rect(egui::Rect::from_min_size(text.pos, text.galley.size())),
                        "{language:?}: {}",
                        text.galley.job.text
                    );
                }
            }
            assert!(found_title, "连接详情弹窗标题未渲染 ({language:?})");
            assert!(found_relay, "连接详情中继地址未渲染 ({language:?})");
        }
    }

    #[test]
    fn control_request_timeout_and_ack_do_not_claim_unconfirmed_success() {
        let mut app = test_app();
        app.status = UiStatus::Controlled;
        app.controller_bindings = vec![demo_controller_binding()];
        let id = RequestId::new();
        app.apply_event(AgentEvent::ControlStatePending(id));
        assert_eq!(
            app.controller_control_mode_label().as_deref(),
            Some("正在同步")
        );
        app.control_ui.pending = Some((
            id,
            Instant::now().checked_sub(Duration::from_secs(6)).unwrap(),
        ));
        app.render_control_permissions(&egui::Context::default());
        assert!(app.control_ui.pending.is_none());
        assert_eq!(
            app.controller_control_mode_label().as_deref(),
            Some("同步失败，可重试")
        );
        app.apply_event(AgentEvent::ControlStateResult(
            remoteops_protocol::ControlStateResult {
                request_id: id,
                state: app.current_control_state(),
                error: None,
            },
        ));
        assert!(app.control_ui.error.is_none());
        app.apply_event(AgentEvent::ControlStatePending(id));
        app.apply_event(AgentEvent::ControlStateResult(
            remoteops_protocol::ControlStateResult {
                request_id: id,
                state: None,
                error: Some("conflict".into()),
            },
        ));
        assert_eq!(app.control_ui.error.as_deref(), Some("conflict"));
    }

    #[test]
    fn failed_default_save_does_not_change_runtime_preference() {
        let mut app = test_app();
        app.control_ui.config = Some(AgentConfig::default());
        let blocker =
            std::env::temp_dir().join(format!("remoteops-default-test-{}", RequestId::new()));
        std::fs::write(&blocker, b"file blocks parent directory").unwrap();
        app.config_path = blocker.join("settings.json");
        app.save_default_control(true);
        assert!(!app.permission_control.default_full_control());
        assert!(!app.control_ui.config.as_ref().unwrap().default_full_control);
        assert!(app.control_ui.error.is_some());
        std::fs::remove_file(blocker).unwrap();
    }

    #[test]
    fn explicit_config_flag_is_preserved_in_ready_startup() {
        let directory = tempfile::tempdir().unwrap();
        let config_path = directory.path().join("explicit-agent.json");
        let profile = ProductProfile {
            env_prefix: "EXPLICIT_CONFIG_TEST".into(),
            ..ProductProfile::default()
        };
        let config = AgentConfig {
            relay: "relay.example.invalid:7443".into(),
            server_name: "relay.example.invalid".into(),
            ..AgentConfig::default()
        };
        config.save_file(&config_path).unwrap();
        let args = Args::parse_for(
            &profile,
            [
                "remoteops-agent-gui",
                "--config",
                config_path.to_str().unwrap(),
            ],
        )
        .unwrap();
        let StartupState::Ready {
            explicit_config, ..
        } = args.into_product_startup(&profile)
        else {
            panic!("有效显式配置应进入 Ready 状态");
        };
        assert!(explicit_config);
    }

    #[test]
    fn existing_portable_config_disables_user_fallback() {
        let directory = tempfile::tempdir().unwrap();
        let portable = directory.path().join("agent-config.json");
        assert!(should_allow_portable_fallback(&portable, &portable, false));
        assert!(!should_allow_portable_fallback(&portable, &portable, true));
        std::fs::write(&portable, b"{}").unwrap();
        assert!(!should_allow_portable_fallback(&portable, &portable, false));
    }

    #[test]
    fn controller_status_reports_one_owner() {
        assert_eq!(test_app().controller_status_label(), "工程师已连接");
    }
    #[test]
    fn controller_mode_labels_follow_ai_binding_in_both_languages() {
        let cases = [
            (None, "控制模式未同步", "Control mode not synced"),
            (
                Some(ControllerControlMode::StepByStep),
                "逐项确认",
                "Step-by-step confirmation",
            ),
            (
                Some(ControllerControlMode::FullAccess),
                "完全控制已启用 · 控制端授权",
                "Full control active · Controller grant",
            ),
            (
                Some(ControllerControlMode::Expired),
                "完全控制已过期，当前逐项确认",
                "Full control expired · Step-by-step",
            ),
            (
                Some(ControllerControlMode::ReadOnly),
                "当前仅允许只读",
                "Read-only",
            ),
            (
                Some(ControllerControlMode::ExternalApproval),
                "写操作需审批",
                "Approval required",
            ),
        ];
        for language in [Language::ZhCn, Language::EnUs] {
            let mut app = test_app();
            app.status = UiStatus::Controlled;
            app.translator = Translator::new(language);
            assert_eq!(app.controller_control_mode_label(), None);
            for (mode, chinese, english) in cases {
                let mut binding = demo_controller_binding();
                binding.control_state = mode.map(|mode| {
                    let mut state = binding.control_state.clone().unwrap();
                    state.mode = mode;
                    state
                });
                binding.controller_control_mode = mode;
                app.apply_event(AgentEvent::ControllerBindingsChanged {
                    bindings: vec![binding],
                });
                let expected = if language == Language::ZhCn {
                    chinese
                } else {
                    english
                };
                assert_eq!(
                    app.controller_control_mode_label().as_deref(),
                    Some(expected)
                );
            }
            app.controller_bindings[0].controller_kind = ControllerKind::Human;
            assert_eq!(app.controller_control_mode_label(), None);
        }
    }

    #[test]
    fn disconnected_and_unbound_controllers_clear_mode_display() {
        for event in [
            AgentEvent::Connecting,
            AgentEvent::Reconnecting {
                message: "test".into(),
                retry_seconds: 1,
            },
            AgentEvent::Stopped,
            AgentEvent::Failed {
                message: "test".into(),
            },
            AgentEvent::ControllerCountChanged {
                active_connections: 0,
            },
            AgentEvent::ControllerBindingsChanged {
                bindings: Vec::new(),
            },
        ] {
            let mut app = test_app();
            app.status = UiStatus::Controlled;
            app.controller_bindings = vec![demo_controller_binding()];
            app.apply_event(event);
            assert!(app.controller_bindings.is_empty());
            assert_eq!(app.controller_control_mode_label(), None);
            app.apply_event(AgentEvent::Connected {
                latest_update: None,
                pairing_code: "test".into(),
                lease_expires_at: Utc::now(),
            });
            assert_eq!(app.controller_control_mode_label(), None);
        }
    }

    #[test]
    fn control_permissions_confirmations_fit_both_languages_and_themes() {
        for language in [Language::ZhCn, Language::EnUs] {
            for appearance in [Appearance::Light, Appearance::Dark] {
                for default_confirmation in [false, true] {
                    let ctx = egui::Context::default();
                    configure_fonts(&ctx);
                    install_style(&ctx);
                    appearance.apply(&ctx);
                    let mut app = test_app();
                    app.translator = Translator::new(language);
                    app.status = UiStatus::Controlled;
                    app.controller_bindings = vec![demo_controller_binding()];
                    app.control_ui.open = true;
                    app.control_ui.confirm_default = default_confirmation;
                    app.control_ui.confirm_local = !default_confirmation;
                    let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, RUNNING_WINDOW_SIZE);
                    let mut last_output = None;
                    for _ in 0..2 {
                        last_output = Some(ctx.run_ui(
                            egui::RawInput {
                                screen_rect: Some(viewport),
                                ..Default::default()
                            },
                            |ui| {
                                app.render_main(ui);
                                app.render_control_permissions(&ctx);
                            },
                        ));
                    }
                    let output = last_output.expect("control permissions modal should render");
                    let close = app.translator.text("control.close");
                    let confirm = app.translator.text("control.confirm");
                    let cancel = app.translator.text("control.cancel");
                    let mut close_rect = None;
                    let mut confirm_rect = None;
                    let mut cancel_rect = None;
                    for shape in &output.shapes {
                        if let egui::Shape::Text(text) = &shape.shape {
                            let rect = egui::Rect::from_min_size(text.pos, text.galley.size());
                            if text.galley.job.text == close {
                                close_rect = Some(rect);
                            } else if text.galley.job.text == confirm {
                                confirm_rect = Some(rect);
                            } else if text.galley.job.text == cancel {
                                cancel_rect = Some(rect);
                            }
                        }
                    }
                    let close_rect = close_rect.expect("控制权限弹窗应实际渲染关闭按钮");
                    assert!(
                        viewport.contains_rect(close_rect),
                        "close button clipped: {language:?} {appearance:?} {close_rect:?}"
                    );
                    if !default_confirmation {
                        // 当前会话完全控制确认条位于滚动区顶部，直接可见且按钮不得重叠或裁切。
                        let confirm_rect =
                            confirm_rect.expect("当前会话二次确认条应实际渲染确认按钮");
                        let cancel_rect =
                            cancel_rect.expect("当前会话二次确认条应实际渲染取消按钮");
                        assert!(
                            viewport.contains_rect(confirm_rect),
                            "confirm button clipped: {language:?} {appearance:?} {confirm_rect:?}"
                        );
                        assert!(
                            viewport.contains_rect(cancel_rect),
                            "cancel button clipped: {language:?} {appearance:?} {cancel_rect:?}"
                        );
                        assert!(
                            cancel_rect.right() < confirm_rect.left(),
                            "confirm/cancel overlapped: {cancel_rect:?} vs {confirm_rect:?}"
                        );
                        assert!(
                            confirm_rect.bottom() < close_rect.top(),
                            "confirm banner overlapped close button: {confirm_rect:?} vs {close_rect:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn localized_main_layout_fits_native_window() {
        for language in [Language::ZhCn, Language::EnUs] {
            for appearance in [Appearance::Light, Appearance::Dark] {
                for mode in [
                    None,
                    Some(ControllerControlMode::StepByStep),
                    Some(ControllerControlMode::FullAccess),
                    Some(ControllerControlMode::Expired),
                    Some(ControllerControlMode::ReadOnly),
                    Some(ControllerControlMode::ExternalApproval),
                ] {
                    let ctx = egui::Context::default();
                    configure_fonts(&ctx);
                    install_style(&ctx);
                    appearance.apply(&ctx);
                    let mut app = test_app();
                    app.translator = Translator::new(language);
                    app.pairing_code = Some("482-915-307".into());
                    app.controller_bindings = vec![demo_controller_binding()];
                    app.controller_bindings[0].control_state = mode.map(|mode| {
                        let mut state = app.controller_bindings[0].control_state.clone().unwrap();
                        state.mode = mode;
                        state
                    });
                    app.controller_bindings[0].controller_control_mode = mode;
                    app.status = UiStatus::Controlled;
                    let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, RUNNING_WINDOW_SIZE);
                    let output = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(viewport),
                            ..Default::default()
                        },
                        |ui| {
                            let content = app.render_main(ui);
                            assert!(
                                viewport.contains_rect(content),
                                "{language:?} {appearance:?}: {content:?}"
                            );
                        },
                    );
                    let mode_label = app.controller_control_mode_label().unwrap();
                    let text_shapes = output
                        .shapes
                        .iter()
                        .filter_map(|shape| match &shape.shape {
                            egui::Shape::Text(text) => Some(text),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    let mode_text = text_shapes
                        .iter()
                        .find(|text| text.galley.job.text.contains(&mode_label))
                        .expect("应实际绘制控制模式文字");
                    assert!(mode_text.galley.job.sections.iter().all(|section| {
                        (section.format.font_id.size - 14.0).abs() < f32::EPSILON
                    }));
                    let mode_rect =
                        egui::Rect::from_min_size(mode_text.pos, mode_text.galley.size());
                    assert!(viewport.contains_rect(mode_rect), "{mode_rect:?}");
                    let settings_text = text_shapes
                        .iter()
                        .find(|text| text.galley.job.text == icons::GEAR)
                        .expect("应实际绘制设置按钮");
                    assert!(mode_rect.right() < settings_text.pos.x);
                }
            }
        }
    }

    #[test]
    fn loading_and_reconnecting_keep_repaints_low_frequency() {
        for status in [
            UiStatus::Connecting,
            UiStatus::Reconnecting("offline".into()),
        ] {
            let ctx = egui::Context::default();
            configure_fonts(&ctx);
            install_style(&ctx);
            let mut app = test_app();
            app.status = status;
            app.active_connections = 0;
            let mut delay = Duration::ZERO;
            // 跳过字体初始化等首帧刷新，检查持续等待时的实际重绘请求。
            for frame in 0..5 {
                let output = ctx.run_ui(
                    egui::RawInput {
                        time: Some(f64::from(frame)),
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            RUNNING_WINDOW_SIZE,
                        )),
                        ..Default::default()
                    },
                    |ui| {
                        app.render_main(ui);
                    },
                );
                delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
            }
            assert!(
                delay >= Duration::from_millis(450),
                "repaint delay: {delay:?}"
            );
            assert!(
                delay <= Duration::from_millis(500),
                "loading animation stalled"
            );
        }
    }

    #[test]
    fn language_and_appearance_persist_and_old_settings_remain_readable() {
        #[derive(Default)]
        struct MemoryStorage(std::collections::HashMap<String, String>);
        impl eframe::Storage for MemoryStorage {
            fn get_string(&self, key: &str) -> Option<String> {
                self.0.get(key).cloned()
            }
            fn set_string(&mut self, key: &str, value: String) {
                self.0.insert(key.into(), value);
            }
            fn remove_string(&mut self, key: &str) {
                self.0.remove(key);
            }
            fn flush(&mut self) {}
        }
        #[derive(Serialize)]
        struct OldSettings {
            language: Option<Language>,
        }
        let mut storage = MemoryStorage::default();
        eframe::set_value(
            &mut storage,
            "settings",
            &OldSettings {
                language: Some(Language::EnUs),
            },
        );
        let old: AgentGuiSettings = eframe::get_value(&storage, "settings").unwrap();
        assert_eq!(old.language, Some(Language::EnUs));
        assert_eq!(old.appearance, None);
        let settings = AgentGuiSettings {
            language: Some(Language::ZhCn),
            appearance: Some(Appearance::Dark),
        };
        eframe::set_value(&mut storage, "settings", &settings);
        let restored: AgentGuiSettings = eframe::get_value(&storage, "settings").unwrap();
        assert_eq!(restored.language, settings.language);
        assert_eq!(restored.appearance, Some(Appearance::Dark));
    }

    #[test]
    fn certificate_confirmation_fits_fixed_window_in_both_languages() {
        for language in [Language::ZhCn, Language::EnUs] {
            let ctx = egui::Context::default();
            configure_fonts(&ctx);
            install_style(&ctx);
            let mut app = test_app();
            app.translator = Translator::new(language);
            app.certificate_confirmation = Some(CertificateConfirmation {
                config: AgentConfig {
                    relay: "relay.very-long-domain.example.com:7443".to_owned(),
                    ..AgentConfig::default()
                },
                fingerprint: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                    .to_owned(),
                reason: "TLS certificate chain verification failed because the root CA is not installed in the system trust store.".to_owned(),
                save_error: None,
            });
            let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, RUNNING_WINDOW_SIZE);
            let mut last_output = None;
            for _ in 0..2 {
                last_output = Some(ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(viewport),
                        ..Default::default()
                    },
                    |ui| {
                        app.render_main(ui);
                        app.render_certificate_confirmation(&ctx);
                    },
                ));
            }
            let output = last_output.expect("should render");
            let trust_text = app.translator.text("agent.certificate.trust_save");
            let mut found_trust = false;
            for shape in &output.shapes {
                if let egui::Shape::Text(text) = &shape.shape
                    && text.galley.job.text == trust_text
                {
                    found_trust = true;
                    let rect = egui::Rect::from_min_size(text.pos, text.galley.size());
                    assert!(
                        viewport.contains_rect(rect),
                        "certificate button clipped ({language:?}): {rect:?}"
                    );
                }
            }
            assert!(found_trust, "expected trust button ({language:?})");
        }
    }

    #[test]
    fn stop_and_exit_confirmations_fit_fixed_window_with_distinct_cancel_labels() {
        for language in [Language::ZhCn, Language::EnUs] {
            for active_connections in [0, 1] {
                let ctx = egui::Context::default();
                configure_fonts(&ctx);
                install_style(&ctx);
                let mut app = test_app();
                app.translator = Translator::new(language);
                app.active_connections = active_connections;
                app.show_stop_confirmation = true;
                let expected_cancel = app.translator.text(if active_connections > 0 {
                    "agent.stop.cancel"
                } else {
                    "agent.exit.cancel"
                });
                let expected_confirm = app.translator.text(if active_connections > 0 {
                    "agent.stop.confirm"
                } else {
                    "agent.exit.confirm"
                });
                let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, RUNNING_WINDOW_SIZE);
                let mut last_output = None;
                for _ in 0..2 {
                    last_output = Some(ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(viewport),
                            ..Default::default()
                        },
                        |ui| {
                            app.render_main(ui);
                            app.render_stop_confirmation(&ctx);
                        },
                    ));
                }
                let output = last_output.expect("should render");
                let mut cancel_rect = None;
                let mut confirm_rect = None;
                for shape in &output.shapes {
                    if let egui::Shape::Text(text) = &shape.shape {
                        if text.galley.job.text == expected_cancel {
                            assert_eq!(
                                text.galley.rows.len(),
                                1,
                                "cancel button wrapped ({language:?}, active={active_connections})"
                            );
                            cancel_rect =
                                Some(egui::Rect::from_min_size(text.pos, text.galley.size()));
                        } else if text.galley.job.text == expected_confirm {
                            assert_eq!(
                                text.galley.rows.len(),
                                1,
                                "confirm button wrapped ({language:?}, active={active_connections})"
                            );
                            confirm_rect =
                                Some(egui::Rect::from_min_size(text.pos, text.galley.size()));
                        }
                    }
                }
                let cancel_rect = cancel_rect.expect("cancel button text should render");
                let confirm_rect = confirm_rect.expect("confirm button text should render");
                assert!(viewport.contains_rect(cancel_rect), "{cancel_rect:?}");
                assert!(viewport.contains_rect(confirm_rect), "{confirm_rect:?}");
                assert!(
                    cancel_rect.right() < confirm_rect.left(),
                    "buttons overlapped: {cancel_rect:?} vs {confirm_rect:?}"
                );
            }
        }
    }

    #[test]
    fn standby_quiet_console_fits_without_code_copy_overlap_or_duplicate_heading() {
        for language in [Language::ZhCn, Language::EnUs] {
            for appearance in [Appearance::Light, Appearance::Dark] {
                for pixels_per_point in [1.0, 1.25, 1.5] {
                    let ctx = egui::Context::default();
                    configure_fonts(&ctx);
                    install_style(&ctx);
                    appearance.apply(&ctx);
                    let mut app = test_app();
                    app.translator = Translator::new(language);
                    app.status = UiStatus::Waiting;
                    app.active_connections = 0;
                    app.pairing_code = Some("482-915-307".into());
                    app.pairing_code_expires_at = Some(Utc::now() + chrono::Duration::minutes(9));
                    app.log_unread = 3;
                    let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, RUNNING_WINDOW_SIZE);
                    let mut input = egui::RawInput {
                        screen_rect: Some(viewport),
                        ..Default::default()
                    };
                    input
                        .viewports
                        .get_mut(&egui::ViewportId::ROOT)
                        .unwrap()
                        .native_pixels_per_point = Some(pixels_per_point);
                    let output = ctx.run_ui(input, |ui| {
                        let content = app.render_main(ui);
                        assert!(
                            viewport.contains_rect(content),
                            "{language:?} {appearance:?} {pixels_per_point}: {content:?}"
                        );
                    });
                    let texts: Vec<_> = output
                        .shapes
                        .iter()
                        .filter_map(|shape| match &shape.shape {
                            egui::Shape::Text(text) => Some(text),
                            _ => None,
                        })
                        .collect();
                    let waiting = app.translator.text("agent.engineer.waiting");
                    let waiting_count = texts
                        .iter()
                        .filter(|text| text.galley.job.text == waiting)
                        .count();
                    assert_eq!(waiting_count, 1, "待机标题不应在状态区重复出现");
                    let code_text = texts
                        .iter()
                        .find(|text| text.galley.job.text == "482-915-307")
                        .expect("待机应渲染分组控制码");
                    let copy_label = app.translator.text("agent.action.copy");
                    let copy_text = texts
                        .iter()
                        .find(|text| text.galley.job.text.contains(&copy_label))
                        .expect("待机应渲染复制控制码按钮");
                    let code_rect =
                        egui::Rect::from_min_size(code_text.pos, code_text.galley.size());
                    let copy_rect =
                        egui::Rect::from_min_size(copy_text.pos, copy_text.galley.size());
                    assert!(viewport.contains_rect(code_rect));
                    assert!(viewport.contains_rect(copy_rect));
                    assert!(
                        code_rect.right() < copy_rect.left(),
                        "控制码与复制按钮重叠 ({language:?} {pixels_per_point}): {code_rect:?} vs {copy_rect:?}"
                    );
                    assert!(
                        texts.iter().any(|text| text.galley.job.text == "3"),
                        "底栏日志按钮应展示未读数字徽章"
                    );
                }
            }
        }
    }

    fn assert_header_pills_case(
        language: Language,
        appearance: Appearance,
        pixels_per_point: f32,
        kinds: &[ControllerKind],
    ) {
        let ctx = egui::Context::default();
        configure_fonts(&ctx);
        install_style(&ctx);
        appearance.apply(&ctx);
        let mut app = test_app();
        app.translator = Translator::new(language);
        app.status = UiStatus::Controlled;
        app.pairing_code = Some("482-915-307".into());
        app.controller_bindings = kinds
            .iter()
            .map(|&kind| {
                let mut binding = demo_controller_binding();
                binding.controller_kind = kind;
                if kind == ControllerKind::Human {
                    binding.control_state = None;
                    binding.controller_control_mode = None;
                }
                binding
            })
            .collect();
        let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, RUNNING_WINDOW_SIZE);
        let mut input = egui::RawInput {
            screen_rect: Some(viewport),
            ..Default::default()
        };
        input
            .viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .native_pixels_per_point = Some(pixels_per_point);
        let output = ctx.run_ui(input, |ui| {
            assert!(viewport.contains_rect(app.render_main(ui)));
        });
        let mut texts = Vec::new();
        let mut rects = Vec::new();
        for clipped in &output.shapes {
            collect_rendered_shapes(&clipped.shape, &mut texts, &mut rects);
        }
        let find_rect = |needle: &str| {
            texts
                .iter()
                .find(|text| text.galley.job.text == needle)
                .map(|text| egui::Rect::from_min_size(text.pos, text.galley.size()))
        };
        let heading_rect = find_rect(&app.connection_heading()).expect("页眉应渲染标题");
        let gear_rect = find_rect(icons::GEAR).expect("页眉应渲染设置齿轮");
        let ai_rect = find_rect(&app.translator.text("agent.controller.ai"));
        let human_rect = find_rect(&app.translator.text("agent.controller.human"));

        assert!(viewport.contains_rect(heading_rect) && viewport.contains_rect(gear_rect));
        assert_eq!(ai_rect.is_some(), kinds.contains(&ControllerKind::Ai));
        assert_eq!(human_rect.is_some(), kinds.contains(&ControllerKind::Human));
        for pill_rect in [ai_rect, human_rect].into_iter().flatten() {
            assert!(viewport.contains_rect(pill_rect));
            assert!(heading_rect.right() < pill_rect.left());
            assert!(pill_rect.right() < gear_rect.left());
        }
        if let (Some(ai_rect), Some(human_rect)) = (ai_rect, human_rect) {
            assert!(ai_rect.right() < human_rect.left());
        }
    }

    #[test]
    fn header_controller_kind_pill_distinguishes_ai_human_and_hybrid_bindings() {
        for language in [Language::ZhCn, Language::EnUs] {
            for appearance in [Appearance::Light, Appearance::Dark] {
                for pixels_per_point in [1.0, 1.25, 1.5] {
                    for kinds in [
                        &[ControllerKind::Ai][..],
                        &[ControllerKind::Human][..],
                        &[ControllerKind::Ai, ControllerKind::Human][..],
                    ] {
                        assert_header_pills_case(language, appearance, pixels_per_point, kinds);
                    }
                }
            }
        }
    }

    fn enclosing_fill_rect(
        rects: &[&egui::epaint::RectShape],
        fill: Color32,
        inner: egui::Rect,
    ) -> Option<egui::Rect> {
        rects
            .iter()
            .filter(|rect| rect.fill == fill && rect.rect.contains_rect(inner))
            .map(|rect| rect.rect)
            .min_by(|a, b| a.area().total_cmp(&b.area()))
    }

    fn build_compact_activity_app(language: Language) -> RemoteOpsAgentApp {
        let mut app = test_app();
        app.options.layout = GuiLayout::Compact;
        app.options.activity = true;
        app.translator = Translator::new(language);
        app.status = UiStatus::Controlled;
        app.pairing_code = Some("482-915-307".into());
        app.pairing_code_expires_at = Some(Utc::now() + chrono::Duration::minutes(9));
        app.controller_bindings = vec![demo_controller_binding()];
        app.apply_event(AgentEvent::ControllerCountChanged {
            active_connections: 1,
        });
        app.apply_event(AgentEvent::OperationStateChanged {
            request_id: RequestId::new(),
            state: AgentOperationState::Running,
        });
        for index in 0..4 {
            app.apply_event(AgentEvent::OperationLog(AgentOperationLog {
                repetition: None,
                request_id: None,
                occurred_at: Utc::now(),
                level: AgentLogLevel::Info,
                message: format!("compact activity row {index} - running diagnostic"),
            }));
        }
        app
    }

    fn assert_compact_activity_case(
        language: Language,
        appearance: Appearance,
        pixels_per_point: f32,
    ) {
        let ctx = egui::Context::default();
        configure_fonts(&ctx);
        install_style(&ctx);
        appearance.apply(&ctx);
        let mut app = build_compact_activity_app(language);
        assert_eq!(app.running_size(), RUNNING_WINDOW_SIZE);
        let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, app.running_size());
        let mut input = egui::RawInput {
            screen_rect: Some(viewport),
            ..Default::default()
        };
        input
            .viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .native_pixels_per_point = Some(pixels_per_point);
        let palette = Palette::for_theme(ctx.theme());
        let output = ctx.run_ui(input, |ui| {
            assert!(viewport.contains_rect(app.render_main(ui)));
        });
        let mut texts = Vec::new();
        let mut rects = Vec::new();
        for clipped in &output.shapes {
            collect_rendered_shapes(&clipped.shape, &mut texts, &mut rects);
        }
        let find_exact = |needle: &str| {
            texts
                .iter()
                .find(|text| text.galley.job.text == needle)
                .map(|text| egui::Rect::from_min_size(text.pos, text.galley.size()))
        };
        let mode_rect =
            find_exact(&app.controller_control_mode_label().unwrap()).expect("应渲染权限卡片文案");
        let perm_card =
            enclosing_fill_rect(&rects, palette.surface, mode_rect).expect("应找到权限卡片外框");
        let activity_title = if language == Language::ZhCn {
            "执行中"
        } else {
            "Executing"
        };
        let activity_rect = find_exact(activity_title).expect("应渲染活动卡片标题");
        let activity_card = enclosing_fill_rect(&rects, palette.surface, activity_rect)
            .expect("应找到活动卡片外框");
        assert!(
            texts
                .iter()
                .any(|text| text.galley.job.text.contains("compact activity row"))
        );
        let code_rect = find_exact("482-915-307").expect("应渲染底部控制码横条");
        let strip_rect = enclosing_fill_rect(&rects, palette.surface_inset, code_rect)
            .expect("应找到控制码横条外框");
        let copy_rect = find_exact(icons::COPY).expect("控制码横条应渲染复制按钮");
        let details_rect =
            find_exact(&app.translator.text("agent.action.advanced_settings")).expect("连接详情");
        let logs_rect = find_exact(&app.translator.text("agent.log.entry")).expect("实时日志");
        let stop_label = app.translator.text("agent.action.stop_remote");
        let stop_rect = texts
            .iter()
            .find(|text| text.galley.job.text.contains(&stop_label))
            .map(|text| egui::Rect::from_min_size(text.pos, text.galley.size()))
            .expect("停止协助");

        let tray_top = RUNNING_WINDOW_SIZE.y - 60.0;
        for rect in [
            perm_card,
            activity_card,
            strip_rect,
            code_rect,
            copy_rect,
            details_rect,
            logs_rect,
            stop_rect,
        ] {
            assert!(viewport.contains_rect(rect), "控件越界: {rect:?}");
        }
        assert!(perm_card.bottom() <= activity_card.top());
        assert!(activity_card.bottom() <= strip_rect.top());
        assert!(strip_rect.contains_rect(copy_rect) && code_rect.right() < copy_rect.left());
        assert!(strip_rect.bottom() <= tray_top);
        assert!(
            details_rect.top() >= tray_top
                && logs_rect.top() >= tray_top
                && stop_rect.top() >= tray_top
        );
        assert!(details_rect.right() < logs_rect.left() && logs_rect.right() < stop_rect.left());
    }

    #[test]
    fn compact_builtin_activity_with_full_rows_keeps_code_strip_and_tray_unoverlapped() {
        for language in [Language::ZhCn, Language::EnUs] {
            for appearance in [Appearance::Light, Appearance::Dark] {
                for pixels_per_point in [1.0, 1.25, 1.5] {
                    assert_compact_activity_case(language, appearance, pixels_per_point);
                }
            }
        }
    }

    #[test]
    fn titlebar_sync_retries_until_success_caps_failures_and_skips_when_minimized() {
        let ctx = egui::Context::default();
        install_style(&ctx);
        Appearance::Light.apply(&ctx);
        let mut app = test_app();
        app.native_hwnd = Some(42);
        let mut calls = 0_u8;

        // 首次失败时不写入缓存，下次可见帧可重试成功。
        app.sync_window_caption_color_with(&ctx, |_, _, _, dark| {
            calls += 1;
            assert!(!dark);
            false
        });
        assert_eq!(app.applied_titlebar_dark, None);
        assert_eq!(calls, 1);

        // 窗口最小化时跳过同步且不消耗重试次数。
        let _ = ctx.run_ui(
            egui::RawInput {
                viewports: std::iter::once((
                    egui::ViewportId::ROOT,
                    egui::ViewportInfo {
                        minimized: Some(true),
                        ..Default::default()
                    },
                ))
                .collect(),
                ..Default::default()
            },
            |_| {},
        );
        app.sync_window_caption_color_with(&ctx, |_, _, _, _| {
            calls += 1;
            true
        });
        assert_eq!(calls, 1);
        assert_eq!(app.applied_titlebar_dark, None);

        // 恢复可见后重试成功并写入缓存，后续相同主题不再重复调用。
        let _ = ctx.run_ui(
            egui::RawInput {
                viewports: std::iter::once((
                    egui::ViewportId::ROOT,
                    egui::ViewportInfo {
                        minimized: Some(false),
                        ..Default::default()
                    },
                ))
                .collect(),
                ..Default::default()
            },
            |_| {},
        );
        app.sync_window_caption_color_with(&ctx, |_, _, _, dark| {
            calls += 1;
            assert!(!dark);
            true
        });
        assert_eq!(app.applied_titlebar_dark, Some(false));
        assert_eq!(calls, 2);
        app.sync_window_caption_color_with(&ctx, |_, _, _, _| {
            calls += 1;
            true
        });
        assert_eq!(calls, 2);

        // 切换主题后若持续失败，最多尝试 MAX_TITLEBAR_SYNC_ATTEMPTS 次即停止。
        Appearance::Dark.apply(&ctx);
        let mut dark_calls = 0_u8;
        for _ in 0..(MAX_TITLEBAR_SYNC_ATTEMPTS + 3) {
            app.sync_window_caption_color_with(&ctx, |_, _, _, dark| {
                assert!(dark);
                dark_calls += 1;
                false
            });
        }
        assert_eq!(dark_calls, MAX_TITLEBAR_SYNC_ATTEMPTS);
        assert_eq!(
            app.applied_titlebar_dark, None,
            "局部失败后不能继续信任旧主题缓存，必须置空以便切回时完整重刷"
        );

        // 切回浅色时因旧缓存已作废，应完整重刷一次并重置失败预算；再次切到深色时恢复重试并成功。
        Appearance::Light.apply(&ctx);
        let mut light_repaint_calls = 0_u8;
        app.sync_window_caption_color_with(&ctx, |_, _, _, dark| {
            assert!(!dark);
            light_repaint_calls += 1;
            true
        });
        assert_eq!(light_repaint_calls, 1, "局部失败后切回浅色必须完整重刷一次");
        assert_eq!(app.applied_titlebar_dark, Some(false));
        app.sync_window_caption_color_with(&ctx, |_, _, _, _| {
            panic!("浅色重刷成功写入缓存后不应重复调用 DWM");
        });
        Appearance::Dark.apply(&ctx);
        let mut retry_calls = 0_u8;
        app.sync_window_caption_color_with(&ctx, |_, _, _, dark| {
            assert!(dark);
            retry_calls += 1;
            true
        });
        assert_eq!(
            retry_calls, 1,
            "往返切回并重刷成功后再切深色应重新获得重试预算"
        );
        assert_eq!(app.applied_titlebar_dark, Some(true));
    }

    #[test]
    fn minimized_window_skips_loading_dots_repaint_request() {
        let ctx = egui::Context::default();
        configure_fonts(&ctx);
        install_style(&ctx);
        let mut app = test_app();
        app.status = UiStatus::Connecting;
        app.active_connections = 0;
        let mut delay = Duration::ZERO;
        for frame in 0..4 {
            let mut input = egui::RawInput {
                time: Some(f64::from(frame)),
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    RUNNING_WINDOW_SIZE,
                )),
                ..Default::default()
            };
            input
                .viewports
                .get_mut(&egui::ViewportId::ROOT)
                .unwrap()
                .minimized = Some(true);
            let output = ctx.run_ui(input, |ui| {
                app.render_main(ui);
            });
            delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        }
        assert!(
            delay > Duration::from_secs(1),
            "最小化时加载三点动画不应继续请求 500ms 重绘：{delay:?}"
        );
    }

    #[test]
    fn log_page_segmented_filters_fit_fixed_window_in_both_languages() {
        for language in [Language::ZhCn, Language::EnUs] {
            let ctx = egui::Context::default();
            configure_fonts(&ctx);
            install_style(&ctx);
            let mut app = test_app();
            app.translator = Translator::new(language);
            app.log_drawer_open = true;
            app.operation_logs.push_back(AgentOperationLog {
                repetition: None,
                request_id: Some(RequestId::new()),
                occurred_at: Utc::now(),
                level: AgentLogLevel::Success,
                message: "check ok".into(),
            });
            let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, RUNNING_WINDOW_SIZE);
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(viewport),
                    ..Default::default()
                },
                |ui| app.render_log_page(ui),
            );
            let expected_filters = [
                app.translator.text("agent.log.filter_all"),
                app.translator.text("agent.log.filter_running"),
                app.translator.text("agent.log.filter_success"),
                app.translator.text("agent.log.filter_error"),
                app.translator.text("agent.log.filter_info"),
            ];
            let mut rendered_texts = Vec::new();
            for shape in &output.shapes {
                if let egui::Shape::Text(text) = &shape.shape {
                    let rect = egui::Rect::from_min_size(text.pos, text.galley.size());
                    assert!(
                        viewport.contains_rect(rect),
                        "日志页文字越界 ({language:?}): {} -> {rect:?}",
                        text.galley.job.text
                    );
                    rendered_texts.push(text.galley.job.text.as_str());
                }
            }
            for filter in &expected_filters {
                assert!(
                    rendered_texts.iter().any(|text| *text == filter),
                    "日志页分段筛选未渲染 ({language:?}): {filter}"
                );
            }
            assert!(
                rendered_texts.iter().any(|text| text.contains("check ok")),
                "日志页应实际渲染日志条目 ({language:?})"
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn preferences_popup_stays_compact_with_close_button_and_hides_resource_sources_for_fixed() {
        fn find_popup_surface_rect(
            shape: &egui::Shape,
            fill: Color32,
            stroke_color: Color32,
            contains: egui::Rect,
        ) -> Option<egui::Rect> {
            match shape {
                egui::Shape::Rect(rect)
                    if rect.fill == fill
                        && rect.stroke.color == stroke_color
                        && rect.rect.contains_rect(contains) =>
                {
                    Some(rect.rect)
                }
                egui::Shape::Vec(children) => children
                    .iter()
                    .rev()
                    .find_map(|child| find_popup_surface_rect(child, fill, stroke_color, contains)),
                _ => None,
            }
        }

        let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, RUNNING_WINDOW_SIZE);
        for (language, appearance) in [
            (Language::ZhCn, Appearance::Dark),
            (Language::EnUs, Appearance::Light),
        ] {
            let ctx = egui::Context::default();
            configure_fonts(&ctx);
            install_style(&ctx);
            appearance.apply(&ctx);
            let mut app = test_app();
            app.translator = Translator::new(language);
            app.appearance = appearance;
            app.options.layout = GuiLayout::Compact;
            app.profile.endpoint = EndpointPolicy::Fixed {
                relay: "relay.example:7443".into(),
                server_name: "relay.example".into(),
            };

            // 先渲染一帧定位右上角齿轮按钮位置。
            let first = ctx.run_ui(
                egui::RawInput {
                    time: Some(1.0),
                    screen_rect: Some(viewport),
                    ..Default::default()
                },
                |ui| {
                    app.render_main(ui);
                },
            );
            let gear_pos = first
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.job.text == icons::GEAR => {
                        Some(egui::Rect::from_min_size(text.pos, text.galley.size()).center())
                    }
                    _ => None,
                })
                .expect("主界面页眉必须渲染齿轮按钮");

            // 点击齿轮打开设置弹层。
            let click_events = vec![
                egui::Event::PointerMoved(gear_pos),
                egui::Event::PointerButton {
                    pos: gear_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: gear_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let _ = ctx.run_ui(
                egui::RawInput {
                    time: Some(1.1),
                    screen_rect: Some(viewport),
                    events: click_events,
                    ..Default::default()
                },
                |ui| {
                    app.render_main(ui);
                },
            );
            let opened = ctx.run_ui(
                egui::RawInput {
                    time: Some(1.5),
                    screen_rect: Some(viewport),
                    ..Default::default()
                },
                |ui| {
                    app.render_main(ui);
                },
            );

            let (close_x_idx, close_x_rect) = opened
                .shapes
                .iter()
                .enumerate()
                .find_map(|(idx, shape)| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.job.text == icons::X => {
                        Some((idx, egui::Rect::from_min_size(text.pos, text.galley.size())))
                    }
                    _ => None,
                })
                .expect("设置弹层必须带显式关闭 × 按钮");
            let palette = Palette::current(&ctx);
            let popup_rect = opened.shapes[..close_x_idx]
                .iter()
                .rev()
                .find_map(|shape| {
                    find_popup_surface_rect(
                        &shape.shape,
                        palette.surface,
                        palette.border_strong,
                        close_x_rect,
                    )
                })
                .expect("应定位到紧凑设置弹层外框");
            assert!(
                popup_rect.width() <= 270.0,
                "设置弹层宽度必须紧凑、四周留出可点击空白，实测={popup_rect:?} close_x={close_x_rect:?}"
            );
            assert!(
                popup_rect.height() <= 285.0,
                "设置弹层高度必须紧凑、不得铺满 375px 窗口，实测={}",
                popup_rect.height()
            );
            let resource_label = app.translator.text("agent.preferences.resource_sources");
            assert!(
                !opened.shapes.iter().any(|shape| matches!(
                    &shape.shape,
                    egui::Shape::Text(text) if text.galley.job.text == resource_label
                )),
                "一级设置弹层不得再展示资源工具来源干扰项"
            );

            // 点击弹层左侧空白处应立刻关闭弹层（不再出现关不掉的困境）。
            let outside_pos = egui::pos2(30.0, 200.0);
            assert!(
                !popup_rect.contains(outside_pos),
                "窗口左侧必须留出足够可点击的空白区域"
            );
            let outside_click = vec![
                egui::Event::PointerMoved(outside_pos),
                egui::Event::PointerButton {
                    pos: outside_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: outside_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let _ = ctx.run_ui(
                egui::RawInput {
                    time: Some(1.6),
                    screen_rect: Some(viewport),
                    events: outside_click,
                    ..Default::default()
                },
                |ui| {
                    app.render_main(ui);
                },
            );
            let closed_outside = ctx.run_ui(
                egui::RawInput {
                    time: Some(2.0),
                    screen_rect: Some(viewport),
                    ..Default::default()
                },
                |ui| {
                    app.render_main(ui);
                },
            );
            assert!(
                !closed_outside.shapes.iter().any(|shape| matches!(
                    &shape.shape,
                    egui::Shape::Text(text) if text.galley.job.text == icons::X
                )),
                "点击设置弹层外部空白区域后必须立即关闭"
            );

            // 再次点击齿轮重新打开，再点击弹层上的 × 按钮也应立刻关闭。
            let reopen_events = vec![
                egui::Event::PointerMoved(gear_pos),
                egui::Event::PointerButton {
                    pos: gear_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: gear_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let _ = ctx.run_ui(
                egui::RawInput {
                    time: Some(2.1),
                    screen_rect: Some(viewport),
                    events: reopen_events,
                    ..Default::default()
                },
                |ui| {
                    app.render_main(ui);
                },
            );
            let reopened = ctx.run_ui(
                egui::RawInput {
                    time: Some(2.5),
                    screen_rect: Some(viewport),
                    ..Default::default()
                },
                |ui| {
                    app.render_main(ui);
                },
            );
            assert!(
                reopened.shapes.iter().any(|shape| matches!(
                    &shape.shape,
                    egui::Shape::Text(text) if text.galley.job.text == icons::X
                )),
                "再次点击齿轮图标应重新打开设置弹层"
            );

            let close_pos = close_x_rect.center();
            let close_events = vec![
                egui::Event::PointerMoved(close_pos),
                egui::Event::PointerButton {
                    pos: close_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: close_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let _ = ctx.run_ui(
                egui::RawInput {
                    time: Some(2.6),
                    screen_rect: Some(viewport),
                    events: close_events,
                    ..Default::default()
                },
                |ui| {
                    app.render_main(ui);
                },
            );
            let closed = ctx.run_ui(
                egui::RawInput {
                    time: Some(3.0),
                    screen_rect: Some(viewport),
                    ..Default::default()
                },
                |ui| {
                    app.render_main(ui);
                },
            );
            assert!(
                !closed.shapes.iter().any(|shape| matches!(
                    &shape.shape,
                    egui::Shape::Text(text) if text.galley.job.text == icons::X
                )),
                "点击 × 后设置弹层必须立即关闭"
            );
        }
    }
}
