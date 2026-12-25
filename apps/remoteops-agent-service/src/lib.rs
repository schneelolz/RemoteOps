//! 可复用的服务宿主；定制产品仅提供资料与约束，无需复制 SCM、停止或状态管理。
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

#[cfg(windows)]
use std::{
    ffi::OsString,
    sync::{Arc, atomic::AtomicBool},
};
use std::{
    fs,
    io::Write,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
};

use anyhow::Context;
use chrono::{DateTime, Utc};
use clap::Parser;
use remoteops_agent::AgentEvent;
use remoteops_agent::{
    AgentCapabilityPolicy, AgentConfig, AgentPermissionControl, AgentRunMode, AgentRuntimeOptions,
    ProductProfile, run_agent_with_options,
};
use remoteops_domain::AgentInstanceId;
use serde::Serialize;
use tokio::sync::watch;

#[cfg(windows)]
const DEFAULT_CONFIG: &str = r"C:\ProgramData\RemoteOps\Agent\agent-config.json";
#[cfg(not(windows))]
const DEFAULT_CONFIG: &str = "/etc/remoteops/agent-config.json";
#[cfg(windows)]
const DEFAULT_STATUS: &str = r"C:\ProgramData\RemoteOps\Agent\runtime-status.json";
#[cfg(not(windows))]
const DEFAULT_STATUS: &str = "/run/remoteops-agent/runtime-status.json";

#[cfg(unix)]
async fn shutdown_signal() -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = interrupt.recv() => {},
        _ = terminate.recv() => {},
    }
    Ok(())
}

#[cfg(not(unix))]
async fn shutdown_signal() -> std::io::Result<()> {
    tokio::signal::ctrl_c().await
}

/// `RemoteOps` Agent 服务宿主参数。
#[derive(Debug, Parser)]
#[command(version, about = "RemoteOps Agent service host")]
struct Args {
    /// Agent 配置文件；服务安装脚本会写入机器级目录。
    #[arg(long)]
    config: Option<PathBuf>,
    /// 服务运行状态文件；停止服务后自动删除。
    #[arg(long)]
    status_file: Option<PathBuf>,
    /// 在前台运行，用于安装前验证配置，不注册 SCM 服务。
    #[arg(long)]
    console: bool,
    /// Validate config, TLS files and writable directories without connecting.
    #[arg(long)]
    check_config: bool,
}

/// 服务宿主定制选项，构建器只提供宿主资料与收紧后的能力。
#[derive(Clone)]
pub struct ServiceOptions {
    service_name: String,
    config_file: Option<PathBuf>,
    status_file: Option<PathBuf>,
    runtime: AgentRuntimeOptions,
}
impl Default for ServiceOptions {
    fn default() -> Self {
        Self::new("RemoteOpsAgent")
    }
}
impl ServiceOptions {
    /// 设置 SCM 内部服务名。
    #[must_use]
    pub fn new(service_name: impl Into<String>) -> Self {
        Self {
            service_name: service_name.into(),
            config_file: None,
            status_file: None,
            runtime: AgentRuntimeOptions::service(ProductProfile::default()),
        }
    }
    /// 覆盖机器级配置与状态文件路径。
    #[must_use]
    pub fn with_paths(mut self, config: PathBuf, status: PathBuf) -> Self {
        self.config_file = Some(config);
        self.status_file = Some(status);
        self
    }
    /// 将服务配置为门户受管目标，必须另行部署登记凭据文件。
    #[must_use]
    pub fn managed(mut self) -> Self {
        self.runtime.pairing_mode = remoteops_protocol::PairingMode::ManagedOnDemand;
        self
    }
    /// 在服务无图形上限之上继续限制为只读。
    #[must_use]
    pub fn read_only(mut self) -> Self {
        self.runtime.capability_policy = AgentCapabilityPolicy::headless().with_read_only();
        self
    }
    /// 为当前目标附加产品操作指引。
    #[must_use]
    pub fn with_guidance(mut self, guidance: Vec<remoteops_domain::TargetGuidance>) -> Self {
        self.runtime.guidance = guidance;
        self
    }
}

#[derive(Clone)]
struct Launch {
    profile: ProductProfile,
    options: ServiceOptions,
    args: ResolvedArgs,
}
#[derive(Clone)]
struct ResolvedArgs {
    config: PathBuf,
    status_file: PathBuf,
    console: bool,
    check_config: bool,
}

fn runtime_options(launch: &Launch, mode: AgentRunMode) -> AgentRuntimeOptions {
    let mut options = launch.options.runtime.clone();
    options.product = launch.profile.clone();
    options.run_mode = mode;
    options.visual_enabled = false;
    options
}

/// 仅供本机服务管理使用的短期状态。
#[derive(Debug, Default, Serialize)]
struct RuntimeStatus {
    /// 当前服务状态。
    status: String,
    /// Agent 实例标识。
    agent_instance_id: Option<AgentInstanceId>,
    /// Relay 地址；不包含凭据。
    relay: Option<String>,
    /// 当前临时控制码。
    pairing_code: Option<String>,
    /// 控制码过期时间。
    pairing_code_expires_at: Option<DateTime<Utc>>,
    /// Relay 公告的可更新版本号。
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_update: Option<String>,
    /// 当前控制端数量。
    active_connections: usize,
}

fn load_config(path: &Path, profile: &ProductProfile) -> anyhow::Result<AgentConfig> {
    let config = AgentConfig::load_service_file_with_profile(path, profile)?
        .resolve_product(profile, None)?;
    config.normalize_and_validate()
}

static NEXT_STATUS_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn reject_reparse_or_symlink(path: &Path, allow_directory: bool) -> anyhow::Result<()> {
    let absolute = std::path::absolute(path)
        .with_context(|| format!("Cannot resolve path / 无法解析路径: {}", path.display()))?;
    if let Ok(meta) = fs::symlink_metadata(&absolute) {
        if is_reparse_or_symlink(&meta) {
            anyhow::bail!(
                "Refusing symlink or reparse point / 拒绝符号链接或重解析点: {}",
                absolute.display()
            );
        }
        if !allow_directory && meta.is_dir() {
            anyhow::bail!(
                "Target path must be a file, not a directory / 目标路径不能是目录: {}",
                absolute.display()
            );
        }
    }
    #[cfg(windows)]
    {
        for ancestor in absolute.ancestors().skip(1) {
            if let Ok(meta) = fs::symlink_metadata(ancestor)
                && is_reparse_or_symlink(&meta)
            {
                anyhow::bail!(
                    "Refusing parent directory with reparse point or symlink / 拒绝包含符号链接或重解析点的父目录: {}",
                    ancestor.display()
                );
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(parent) = absolute.parent()
            && let Ok(meta) = fs::symlink_metadata(parent)
            && is_reparse_or_symlink(&meta)
        {
            anyhow::bail!(
                "Refusing symlink parent directory / 拒绝符号链接父目录: {}",
                parent.display()
            );
        }
    }
    Ok(())
}

fn replace_file_atomically(temporary: &Path, target: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        const ERROR_ACCESS_DENIED: i32 = 5;
        const ERROR_SHARING_VIOLATION: i32 = 32;
        let mut delay_ms = 10_u64;
        for attempt in 0..5 {
            // Rust 标准库在 Windows 上调用 MoveFileExW(..., MOVEFILE_REPLACE_EXISTING) 原子覆盖，
            // 避免先 remove_file 造成的目标文件消失窗口；仅对短暂共享冲突做有界重试。
            match fs::rename(temporary, target) {
                Ok(()) => return Ok(()),
                Err(error)
                    if attempt < 4
                        && (error.kind() == std::io::ErrorKind::PermissionDenied
                            || matches!(
                                error.raw_os_error(),
                                Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
                            )) =>
                {
                    std::thread::sleep(Duration::from_millis(delay_ms));
                    delay_ms = delay_ms.saturating_mul(2);
                }
                Err(error) => return Err(error),
            }
        }
        fs::rename(temporary, target)
    }
    #[cfg(not(windows))]
    {
        fs::rename(temporary, target)
    }
}

fn remove_status_file_safely(path: &Path) {
    if reject_reparse_or_symlink(path, false).is_ok() {
        let _ = fs::remove_file(path);
    }
}

fn write_status_checked(path: &Path, status: &RuntimeStatus) -> anyhow::Result<()> {
    reject_reparse_or_symlink(path, false)?;
    let contents = serde_json::to_vec_pretty(status)?;
    let parent = path.parent().context("Status path has no parent")?;
    fs::create_dir_all(parent)?;
    reject_reparse_or_symlink(path, false)?;
    let file_name = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .filter(|name| !name.is_empty())
        .unwrap_or("runtime-status.json");
    let seq = NEXT_STATUS_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let unique = remoteops_domain::RequestId::new();
    let temporary = parent.join(format!(
        ".{file_name}.{}.{seq}.{unique}.tmp",
        std::process::id()
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let write_and_replace = (|| -> anyhow::Result<()> {
        {
            let mut file = options.open(&temporary)?;
            file.write_all(&contents)?;
            file.sync_all()?;
        }
        reject_reparse_or_symlink(path, false)?;
        replace_file_atomically(&temporary, path)?;
        Ok(())
    })();
    if let Err(error) = write_and_replace {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

fn write_status(path: &Path, status: &RuntimeStatus) {
    if let Err(error) = write_status_checked(path, status) {
        eprintln!("Cannot publish Agent runtime status: {error}");
    }
}

fn verify_directory_writable(directory: &Path, label: &str) -> anyhow::Result<()> {
    reject_reparse_or_symlink(directory, true).with_context(|| {
        format!(
            "Invalid {label} directory ({}) / {label} 目录不可用：拒绝符号链接或重解析点",
            directory.display()
        )
    })?;
    if directory.exists() && !directory.is_dir() {
        anyhow::bail!(
            "{label} path is not a directory ({}) / {label} 路径不是目录，请检查配置",
            directory.display()
        );
    }
    fs::create_dir_all(directory).with_context(|| {
        format!(
            "Cannot create {label} directory '{}' (check service account write permissions / ACL) / 无法创建 {label} 目录，请检查服务运行账户的写入权限",
            directory.display()
        )
    })?;
    reject_reparse_or_symlink(directory, true)?;
    let probe = directory.join(format!(
        ".remoteops-write-probe-{}-{}.tmp",
        std::process::id(),
        remoteops_domain::RequestId::new()
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let probe_result = (|| -> std::io::Result<()> {
        {
            let mut file = options.open(&probe)?;
            file.write_all(b"remoteops-check-config")?;
            file.sync_all()?;
        }
        fs::remove_file(&probe)?;
        Ok(())
    })();
    if let Err(error) = probe_result {
        let _ = fs::remove_file(&probe);
        anyhow::bail!(
            "{label} directory '{}' is not writable by the current account ({error}). Ensure the service account has write/modify permission on this directory / {label} 目录不可写（{error}），请确认服务运行账户对该目录具备写入权限",
            directory.display()
        );
    }
    Ok(())
}

fn validate_service_config(
    config: &AgentConfig,
    pairing_mode: remoteops_protocol::PairingMode,
) -> anyhow::Result<()> {
    if let Some(ca) = config.ca_cert.as_deref() {
        remoteops_protocol::load_client_config(ca).with_context(|| {
            format!(
                "Invalid or unreadable CA certificate '{}' (must contain valid PEM-encoded X.509 certificate) / CA 证书 '{}' 无法读取或 PEM 格式无效，请确认文件权限和证书内容",
                ca.display(),
                ca.display()
            )
        })?;
    }
    let state_parent = config
        .state_file
        .parent()
        .context("State file path has no parent directory / state_file 缺少父目录")?;
    verify_directory_writable(state_parent, "state_file parent")?;
    verify_directory_writable(&config.transfer_root, "transfer_root")?;
    remoteops_agent::validate_managed_enrollment(config, pairing_mode)?;
    Ok(())
}

fn update_status_from_event(path: &Path, status: &mut RuntimeStatus, event: AgentEvent) {
    match event {
        AgentEvent::Started {
            agent_instance_id,
            relay,
            ..
        } => {
            "started".clone_into(&mut status.status);
            status.agent_instance_id = Some(agent_instance_id);
            status.relay = Some(relay);
        }
        AgentEvent::Connecting => {
            "connecting".clone_into(&mut status.status);
            status.latest_update = None;
        }
        AgentEvent::Connected {
            pairing_code,
            lease_expires_at,
            latest_update,
        } => {
            "waiting".clone_into(&mut status.status);
            status.pairing_code = Some(pairing_code);
            status.pairing_code_expires_at = Some(lease_expires_at);
            status.latest_update = latest_update;
        }
        AgentEvent::Registered { latest_update, .. } => {
            "registered_waiting".clone_into(&mut status.status);
            status.pairing_code = None;
            status.pairing_code_expires_at = None;
            status.latest_update = latest_update;
        }
        AgentEvent::LeaseRenewed { lease_expires_at } => {
            if status.pairing_code.is_some() {
                status.pairing_code_expires_at = Some(lease_expires_at);
            }
        }
        AgentEvent::ControllerCountChanged { active_connections } => {
            status.active_connections = active_connections;
            status.status = if active_connections == 0 {
                if status.pairing_code.is_some() {
                    "waiting".to_owned()
                } else {
                    "registered_waiting".to_owned()
                }
            } else {
                "controlled".to_owned()
            };
        }
        AgentEvent::ControllerBindingsChanged { .. } => {}
        // 操作日志不改变服务状态，避免按输出行重复写入状态文件。
        AgentEvent::OperationLog(_)
        | AgentEvent::OperationPresentation { .. }
        | AgentEvent::OperationOutputUpdate { .. }
        | AgentEvent::OperationContext { .. }
        | AgentEvent::OperationStateChanged { .. }
        | AgentEvent::ConnectionEpoch(_)
        | AgentEvent::ScopedOperation { .. }
        | AgentEvent::ControlStatePending(_)
        | AgentEvent::ControlStateResult(_) => return,
        AgentEvent::Reconnecting { .. } => {
            "reconnecting".clone_into(&mut status.status);
            status.active_connections = 0;
            status.pairing_code = None;
            status.pairing_code_expires_at = None;
        }
        AgentEvent::Stopped => "stopped".clone_into(&mut status.status),
        AgentEvent::Failed { .. } => "failed".clone_into(&mut status.status),
    }
    write_status(path, status);
}

#[cfg(windows)]
#[allow(clippy::wildcard_imports)]
mod windows_host {
    use super::*;
    use windows_service::{
        define_windows_service,
        service::{
            ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
            ServiceType,
        },
        service_control_handler::{self, ServiceControlHandlerResult},
    };

    define_windows_service!(ffi_service_main, service_main);

    static LAUNCH: std::sync::OnceLock<Launch> = std::sync::OnceLock::new();

    /// 通过 Windows SCM 启动服务入口。
    pub fn start(launch: Launch) -> anyhow::Result<()> {
        let service_name = launch.options.service_name.clone();
        LAUNCH
            .set(launch)
            .map_err(|_| anyhow::anyhow!("服务宿主不能重复启动"))?;
        windows_service::service_dispatcher::start(service_name, ffi_service_main)
            .context("无法注册 RemoteOps Agent Windows Service")?;
        Ok(())
    }

    fn service_main(_arguments: Vec<OsString>) {
        let Some(launch) = LAUNCH.get() else {
            return;
        };
        if let Err(error) = run(launch) {
            eprintln!("RemoteOps Agent Windows Service 运行失败：{error:#}");
        }
    }

    fn finalize_service_stop(
        status_handle: service_control_handler::ServiceStatusHandle,
        status_stop: &Arc<AtomicBool>,
        status_done: &mpsc::Receiver<()>,
        status_thread: std::thread::JoinHandle<()>,
        status_file: &Path,
        checkpoint: &mut u32,
        success: bool,
    ) {
        *checkpoint = checkpoint.saturating_add(1);
        let _ = status_handle.set_service_status(stop_pending_status(*checkpoint));
        let mut exited = false;
        for _ in 0..5 {
            match status_done.recv_timeout(Duration::from_secs(1)) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    exited = true;
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    *checkpoint = checkpoint.saturating_add(1);
                    let _ = status_handle.set_service_status(stop_pending_status(*checkpoint));
                }
            }
        }
        if !exited {
            status_stop.store(true, Ordering::Release);
            exited = matches!(
                status_done.recv_timeout(Duration::from_secs(1)),
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected)
            );
        }
        if exited {
            let _ = status_thread.join();
        }
        remove_status_file_safely(status_file);
        let _ = status_handle.set_service_status(stopped_status(success));
    }

    #[allow(clippy::too_many_lines)]
    fn run(launch: &Launch) -> anyhow::Result<()> {
        let args = &launch.args;
        let (shutdown_sender, shutdown_receiver) = watch::channel(false);
        let handler_shutdown = shutdown_sender.clone();
        let status_handle =
            service_control_handler::register(&launch.options.service_name, move |control| {
                match control {
                    ServiceControl::Stop | ServiceControl::Shutdown => {
                        let _ = handler_shutdown.send(true);
                        ServiceControlHandlerResult::NoError
                    }
                    ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                    _ => ServiceControlHandlerResult::NotImplemented,
                }
            })?;
        status_handle.set_service_status(start_pending_status(1))?;

        let status_file = args.status_file.clone();
        let (event_sender, event_receiver) = mpsc::channel();
        let status_stop = Arc::new(AtomicBool::new(false));
        let thread_stop = status_stop.clone();
        let (status_done_tx, status_done_rx) = mpsc::sync_channel::<()>(1);
        let status_thread = std::thread::spawn(move || {
            let mut status = RuntimeStatus {
                status: "starting".to_owned(),
                ..RuntimeStatus::default()
            };
            write_status(&status_file, &status);
            loop {
                if thread_stop.load(Ordering::Acquire) {
                    break;
                }
                match event_receiver.recv_timeout(Duration::from_millis(200)) {
                    Ok(event) => update_status_from_event(&status_file, &mut status, event),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            let _ = status_done_tx.try_send(());
        });
        let mut stop_checkpoint: u32 = 1;

        let config = match load_config(&args.config, &launch.profile) {
            Ok(config) => config,
            Err(error) => {
                eprintln!("RemoteOps Agent 配置加载失败：{error:#}");
                drop(event_sender);
                finalize_service_stop(
                    status_handle,
                    &status_stop,
                    &status_done_rx,
                    status_thread,
                    &args.status_file,
                    &mut stop_checkpoint,
                    false,
                );
                return Err(error);
            }
        };
        status_handle.set_service_status(start_pending_status(2))?;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .context("无法创建 Agent Service 异步运行时");
        let runtime = match runtime {
            Ok(runtime) => runtime,
            Err(error) => {
                drop(event_sender);
                finalize_service_stop(
                    status_handle,
                    &status_stop,
                    &status_done_rx,
                    status_thread,
                    &args.status_file,
                    &mut stop_checkpoint,
                    false,
                );
                return Err(error);
            }
        };
        status_handle.set_service_status(running_status())?;

        let agent_shutdown_receiver = shutdown_receiver.clone();
        let mut stop_receiver = shutdown_receiver;
        let permission = AgentPermissionControl::from_config(&config);
        let agent = run_agent_with_options(
            config,
            Some(event_sender),
            agent_shutdown_receiver,
            permission,
            runtime_options(launch, AgentRunMode::WindowsService),
        );
        let status_for_stop = status_handle;
        let result = runtime.block_on(async move {
            tokio::pin!(agent);
            tokio::select! {
                result = &mut agent => result,
                changed = stop_receiver.changed() => {
                    if changed.is_ok() && *stop_receiver.borrow() {
                        let _ = status_for_stop.set_service_status(stop_pending_status(1));
                    }
                    agent.await
                }
            }
        });
        let _ = shutdown_sender.send(true);
        // 先确保后台异步任务和状态发布线程结束、删除状态文件，最后再向 SCM 上报 Stopped。
        drop(runtime);
        finalize_service_stop(
            status_handle,
            &status_stop,
            &status_done_rx,
            status_thread,
            &args.status_file,
            &mut stop_checkpoint,
            result.is_ok(),
        );
        result
    }

    fn start_pending_status(checkpoint: u32) -> ServiceStatus {
        ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::StartPending,
            controls_accepted: ServiceControlAccept::empty(),
            exit_code: ServiceExitCode::Win32(0),
            checkpoint,
            wait_hint: Duration::from_secs(10),
            process_id: None,
        }
    }

    fn stop_pending_status(checkpoint: u32) -> ServiceStatus {
        ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::StopPending,
            controls_accepted: ServiceControlAccept::empty(),
            exit_code: ServiceExitCode::Win32(0),
            checkpoint,
            wait_hint: Duration::from_secs(30),
            process_id: None,
        }
    }

    fn running_status() -> ServiceStatus {
        ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Running,
            controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: Duration::from_secs(10),
            process_id: None,
        }
    }

    fn stopped_status(success: bool) -> ServiceStatus {
        ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Stopped,
            controls_accepted: ServiceControlAccept::empty(),
            exit_code: if success {
                ServiceExitCode::Win32(0)
            } else {
                ServiceExitCode::Win32(1)
            },
            checkpoint: 0,
            wait_hint: Duration::from_secs(1),
            process_id: None,
        }
    }
}

async fn run_foreground(launch: &Launch) -> anyhow::Result<()> {
    let args = &launch.args;
    let config = load_config(&args.config, &launch.profile)?;
    let (event_sender, event_receiver) = mpsc::channel();
    let status_file = args.status_file.clone();
    let status_thread = std::thread::spawn(move || {
        let mut status = RuntimeStatus {
            status: "starting".to_owned(),
            ..RuntimeStatus::default()
        };
        write_status(&status_file, &status);
        while let Ok(event) = event_receiver.recv() {
            let previous = status.status.clone();
            update_status_from_event(&status_file, &mut status, event);
            if previous != status.status {
                eprintln!("Agent state: {}", status.status);
            }
        }
        remove_status_file_safely(&status_file);
    });
    let (shutdown_sender, shutdown_receiver) = watch::channel(false);
    let permission = AgentPermissionControl::from_config(&config);
    let mut task = tokio::spawn(run_agent_with_options(
        config,
        Some(event_sender),
        shutdown_receiver,
        permission,
        runtime_options(launch, AgentRunMode::Console),
    ));
    let result = tokio::select! {
        result = &mut task => result.context("Agent Service task failed")?,
        signal = shutdown_signal() => {
            signal.context("Cannot listen for shutdown signals")?;
            let _ = shutdown_sender.send(true);
            if let Ok(result) = tokio::time::timeout(Duration::from_secs(10), &mut task).await {
                result.context("Agent Service shutdown task failed")?
            } else {
                task.abort();
                let _ = task.await;
                Err(anyhow::anyhow!("Agent Service shutdown timed out"))
            }
        }
    };
    let _ = status_thread.join();
    result
}

/// 运行标准或定制服务产品；共享 SCM、控制台验证、状态和退出管理。
/// # Errors
/// 产品、参数、配置或服务生命周期失败时返回错误。
pub fn run(profile: ProductProfile, options: ServiceOptions) -> anyhow::Result<()> {
    profile.validate()?;
    if options.service_name.is_empty()
        || options.service_name.len() > 128
        || options
            .service_name
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '/' | '\\'))
    {
        anyhow::bail!("服务名无效");
    }
    let args = Args::parse();
    let product_directory = if profile.legacy_remoteops_paths {
        PathBuf::from(DEFAULT_CONFIG)
            .parent()
            .context("内置服务配置路径缺少父目录")?
            .to_path_buf()
    } else {
        #[cfg(windows)]
        let root = std::env::var_os("ProgramData")
            .map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from);
        #[cfg(not(windows))]
        let root = PathBuf::from("/var/lib");
        root.join(&profile.directory_name).join("Agent")
    };
    let default_status = if profile.legacy_remoteops_paths {
        PathBuf::from(DEFAULT_STATUS)
    } else {
        product_directory.join("runtime-status.json")
    };
    let launch = Launch {
        args: ResolvedArgs {
            config: args
                .config
                .or(options.config_file.clone())
                .unwrap_or_else(|| product_directory.join(&profile.config_file_name)),
            status_file: args
                .status_file
                .or(options.status_file.clone())
                .unwrap_or(default_status),
            console: args.console,
            check_config: args.check_config,
        },
        profile,
        options,
    };
    remoteops_agent::initialize_tracing();
    if launch.args.check_config {
        let config = load_config(&launch.args.config, &launch.profile)?;
        validate_service_config(&config, launch.options.runtime.pairing_mode)?;
        println!("Agent configuration validated");
        return Ok(());
    }
    if launch.args.console || cfg!(not(windows)) {
        return tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(run_foreground(&launch));
    }
    #[cfg(windows)]
    {
        windows_host::start(launch)
    }
    #[cfg(not(windows))]
    {
        unreachable!()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn service_status_is_private_and_clears_expired_pairing() {
        let dir = std::env::temp_dir().join(format!("remoteops-status-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("status.json");
        let mut status = RuntimeStatus::default();
        update_status_from_event(
            &path,
            &mut status,
            AgentEvent::Connected {
                latest_update: None,
                pairing_code: "123-456-789".into(),
                lease_expires_at: Utc::now(),
            },
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        update_status_from_event(
            &path,
            &mut status,
            AgentEvent::Reconnecting {
                message: "offline".into(),
                retry_seconds: 1,
            },
        );
        let data: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(data["pairing_code"].is_null());
        assert_eq!(data["status"], "reconnecting");
        fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod operation_log_tests {
    use super::*;
    use remoteops_agent::{AgentLogLevel, AgentOperationLog};

    /// 日志事件不产生服务状态文件，也不改变当前运行状态。
    #[test]
    fn operation_log_does_not_publish_runtime_status() {
        let path = std::env::temp_dir().join(format!(
            "remoteops-log-status-{}.json",
            remoteops_domain::RequestId::new()
        ));
        let mut status = RuntimeStatus {
            status: "controlled".to_owned(),
            ..RuntimeStatus::default()
        };
        update_status_from_event(
            &path,
            &mut status,
            AgentEvent::OperationLog(AgentOperationLog {
                repetition: None,
                request_id: None,
                occurred_at: Utc::now(),
                level: AgentLogLevel::Info,
                message: "example command output".to_owned(),
            }),
        );
        assert_eq!(status.status, "controlled");
        assert!(!path.exists());
        update_status_from_event(
            &path,
            &mut status,
            AgentEvent::OperationContext {
                request_id: remoteops_domain::RequestId::new(),
                kind: remoteops_agent::AgentOperationKind::Ssh,
                shell: None,
                source: remoteops_domain::EventSource::Ai,
                resource_id: None,
            },
        );
        assert_eq!(status.status, "controlled");
        assert!(!path.exists());
        for state in [
            remoteops_agent::AgentOperationState::Running,
            remoteops_agent::AgentOperationState::Succeeded,
            remoteops_agent::AgentOperationState::Failed,
        ] {
            update_status_from_event(
                &path,
                &mut status,
                AgentEvent::OperationStateChanged {
                    request_id: remoteops_domain::RequestId::new(),
                    state,
                },
            );
            assert_eq!(status.status, "controlled");
            assert!(!path.exists());
        }
    }
}

#[cfg(test)]
mod product_tests {
    use super::*;
    #[test]
    fn service_defaults_use_machine_config_directory() {
        let directory =
            std::env::temp_dir().join(format!("remoteops-service-config-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let config_file = directory.join("agent-config.json");
        fs::write(&config_file, b"{}").unwrap();
        let profile = ProductProfile {
            id: "service-path-test".into(),
            endpoint: remoteops_agent::EndpointPolicy::Fixed {
                relay: "relay.example.invalid:7443".into(),
                server_name: "relay.example.invalid".into(),
            },
            legacy_remoteops_paths: false,
            ..ProductProfile::default()
        };
        let config = load_config(&config_file, &profile).unwrap();
        assert_eq!(config.state_file.parent(), Some(directory.as_path()));
        assert_eq!(config.transfer_root, directory.join("transfer"));
        fs::remove_file(config_file).unwrap();
        fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn custom_service_and_console_share_the_product_ceiling() {
        let launch = Launch {
            profile: ProductProfile {
                id: "ops-center".into(),
                legacy_remoteops_paths: false,
                ..ProductProfile::default()
            },
            options: ServiceOptions::new("OpsCenterAgent").managed().read_only(),
            args: ResolvedArgs {
                config: "config.json".into(),
                status_file: "status.json".into(),
                console: false,
                check_config: false,
            },
        };
        for mode in [AgentRunMode::WindowsService, AgentRunMode::Console] {
            let options = runtime_options(&launch, mode);
            assert_eq!(options.product.id, "ops-center");
            assert_eq!(options.run_mode, mode);
            assert!(!options.visual_enabled);
            assert!(!options.capability_policy.visual_allowed());
            assert!(options.capability_policy.read_only());
            assert_eq!(
                options.pairing_mode,
                remoteops_protocol::PairingMode::ManagedOnDemand
            );
        }
    }

    #[test]
    fn write_status_replaces_atomically_and_leaves_no_temp_files() {
        let dir = std::env::temp_dir().join(format!(
            "remoteops-status-atomic-{}",
            remoteops_domain::RequestId::new()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("runtime-status.json");

        let first = RuntimeStatus {
            status: "starting".into(),
            ..RuntimeStatus::default()
        };
        write_status_checked(&path, &first).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap()["status"],
            "starting"
        );

        let second = RuntimeStatus {
            status: "waiting".into(),
            pairing_code: Some("111-222-333".into()),
            ..RuntimeStatus::default()
        };
        write_status_checked(&path, &second).unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(parsed["status"], "waiting");
        assert_eq!(parsed["pairing_code"], "111-222-333");

        let entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["runtime-status.json".to_owned()]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_status_rejects_directory_and_reparse_or_symlink_target() {
        let dir = std::env::temp_dir().join(format!(
            "remoteops-status-link-{}",
            remoteops_domain::RequestId::new()
        ));
        fs::create_dir_all(&dir).unwrap();
        let status = RuntimeStatus {
            status: "waiting".into(),
            ..RuntimeStatus::default()
        };

        // 目标是目录时必须拒绝
        let as_dir = dir.join("status-dir");
        fs::create_dir_all(&as_dir).unwrap();
        assert!(write_status_checked(&as_dir, &status).is_err());

        // 目标父目录为重解析点 / 符号链接时必须拒绝
        let real_target = dir.join("real");
        fs::create_dir_all(&real_target).unwrap();
        let link_dir = dir.join("link");
        #[cfg(windows)]
        {
            let created = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &link_dir.to_string_lossy(),
                    &real_target.to_string_lossy(),
                ])
                .output()
                .is_ok_and(|out| out.status.success());
            if created {
                let err = write_status_checked(&link_dir.join("runtime-status.json"), &status)
                    .unwrap_err();
                assert!(
                    err.to_string().contains("reparse") || err.to_string().contains("重解析点")
                );
                let _ = fs::remove_dir(&link_dir);
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real_target, &link_dir).unwrap();
            let err =
                write_status_checked(&link_dir.join("runtime-status.json"), &status).unwrap_err();
            assert!(err.to_string().contains("symlink"));
            let _ = fs::remove_file(&link_dir);
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn check_config_validates_pem_and_rejects_unwritable_directories() {
        let root = std::env::temp_dir().join(format!(
            "remoteops-check-config-{}",
            remoteops_domain::RequestId::new()
        ));
        let state_dir = root.join("state");
        let transfer_dir = root.join("transfer");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&transfer_dir).unwrap();

        let mut config = AgentConfig {
            relay: "relay.example.invalid:7443".into(),
            server_name: "relay.example.invalid".into(),
            state_file: state_dir.join("agent-state.json"),
            transfer_root: transfer_dir.clone(),
            ..AgentConfig::default()
        };

        // 1) 正常可写目录通过且不遗留探针文件
        validate_service_config(&config, remoteops_protocol::PairingMode::AutoPerBoot).unwrap();
        assert_eq!(fs::read_dir(&state_dir).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&transfer_dir).unwrap().count(), 0);

        // 2) 无效 PEM CA 证书必须被拒绝
        let bad_ca = root.join("bad-ca.pem");
        fs::write(&bad_ca, b"this is not a pem certificate").unwrap();
        config.ca_cert = Some(bad_ca);
        let ca_err = validate_service_config(&config, remoteops_protocol::PairingMode::AutoPerBoot)
            .unwrap_err();
        assert!(format!("{ca_err:#}").contains("CA certificate"));
        config.ca_cert = None;

        // 3) transfer_root 指向普通文件（非可写目录）必须被拒绝
        let blocker_file = root.join("not-a-directory");
        fs::write(&blocker_file, b"file").unwrap();
        config.transfer_root = blocker_file;
        assert!(
            validate_service_config(&config, remoteops_protocol::PairingMode::AutoPerBoot).is_err()
        );
        config.transfer_root = transfer_dir;

        // 4) 真正只读目录（无写入权限）必须被 --check-config 探针拒绝
        let readonly_dir = root.join("readonly-dir");
        fs::create_dir_all(&readonly_dir).unwrap();
        #[cfg(windows)]
        {
            struct DenyWriteGuard {
                dir: PathBuf,
                user: String,
            }
            impl Drop for DenyWriteGuard {
                fn drop(&mut self) {
                    let _ = std::process::Command::new("icacls.exe")
                        .arg(&self.dir)
                        .arg("/remove:d")
                        .arg(&self.user)
                        .output();
                }
            }
            let current_user = std::env::var("USERNAME").unwrap_or_default();
            if !current_user.is_empty()
                && std::process::Command::new("icacls.exe")
                    .arg(&readonly_dir)
                    .arg("/deny")
                    .arg(format!("{current_user}:(WD,AD)"))
                    .output()
                    .is_ok_and(|out| out.status.success())
            {
                let _guard = DenyWriteGuard {
                    dir: readonly_dir.clone(),
                    user: current_user,
                };
                config.state_file = readonly_dir.join("agent-state.json");
                let err =
                    validate_service_config(&config, remoteops_protocol::PairingMode::AutoPerBoot)
                        .unwrap_err();
                assert!(
                    err.to_string().contains("not writable"),
                    "unexpected error: {err}"
                );
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&readonly_dir, fs::Permissions::from_mode(0o555)).unwrap();
            config.state_file = readonly_dir.join("agent-state.json");
            let err =
                validate_service_config(&config, remoteops_protocol::PairingMode::AutoPerBoot)
                    .unwrap_err();
            assert!(
                err.to_string().contains("not writable"),
                "unexpected error: {err}"
            );
            let _ = fs::set_permissions(&readonly_dir, fs::Permissions::from_mode(0o755));
        }

        fs::remove_dir_all(&root).unwrap();
    }
}
