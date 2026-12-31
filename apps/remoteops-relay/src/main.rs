//! `RemoteOps` Relay 的服务入口。
//!
//! 网络监听和宿主生命周期在这里处理；配对、Owner、审批、租约和转发规则
//! 由 `relay` 模块统一维护，入口代码不自行决定权限。

mod admin;
mod admin_credentials;
mod enrollment;
mod portal;
mod relay;
mod turn;

use std::{path::PathBuf, sync::Arc};

use anyhow::Context;
use chrono::Duration;
use clap::Parser;
use remoteops_domain::ControllerOwnerId;
use remoteops_protocol::load_server_config;
use tokio::{net::TcpListener, sync::Semaphore, time};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::relay::Relay;

const HEALTH_MAX_CONNECTIONS: usize = 32;
const HEALTH_IO_TIMEOUT: time::Duration = time::Duration::from_secs(2);

/// `RemoteOps` TLS 中继服务。
#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    /// `MiniRTC` TURN 凭据签发配置。缺省时 TCP 媒体照常工作。
    #[arg(long, env = "REMOTEOPS_TURN_CONFIG")]
    turn_config: Option<PathBuf>,
    /// 经发布核验的产品版本目录 JSON。缺省时不公告版本。
    #[arg(long, env = "REMOTEOPS_RELEASE_CATALOG")]
    release_catalog: Option<PathBuf>,
    /// TLS 业务监听地址。
    #[arg(long, env = "REMOTEOPS_RELAY_BIND", default_value = "0.0.0.0:7443")]
    bind: String,
    /// Docker 健康检查监听地址。
    #[arg(long, env = "REMOTEOPS_HEALTH_BIND", default_value = "0.0.0.0:8080")]
    health_bind: String,
    /// Web 管理服务监听地址；未配置管理凭据时不启动。
    #[arg(long, env = "REMOTEOPS_ADMIN_ADDR", default_value = "127.0.0.1:18081")]
    admin_bind: String,
    /// PEM 服务端证书。
    #[arg(long, env = "REMOTEOPS_TLS_CERT", default_value = "/data/tls/cert.pem")]
    tls_cert: PathBuf,
    /// PEM 服务端私钥。
    #[arg(long, env = "REMOTEOPS_TLS_KEY", default_value = "/data/tls/key.pem")]
    tls_key: PathBuf,
    /// Relay 重启恢复所使用的状态文件。
    #[arg(
        long,
        env = "REMOTEOPS_STATE_FILE",
        default_value = "/data/relay-state.json"
    )]
    state_file: PathBuf,
    /// 首次启动生成自签名证书时写入的 SAN；逗号分隔。
    #[arg(
        long,
        env = "REMOTEOPS_TLS_SANS",
        value_delimiter = ',',
        default_value = "localhost,127.0.0.1,remoteops-relay"
    )]
    tls_sans: Vec<String>,
    /// Agent 心跳续租后的租约分钟数。
    #[arg(long, env = "REMOTEOPS_LEASE_MINUTES", default_value_t = 10)]
    lease_minutes: i64,
    /// 测试环境可用的秒级租约；设置后优先于 lease-minutes。
    #[arg(long, env = "REMOTEOPS_LEASE_SECONDS")]
    lease_seconds: Option<u64>,
    /// Agent 建议心跳间隔秒数。
    #[arg(long, env = "REMOTEOPS_HEARTBEAT_SECONDS", default_value_t = 15)]
    heartbeat_seconds: u64,
    /// 同时处理的 TLS 业务连接上限。
    #[arg(long, env = "REMOTEOPS_MAX_CONNECTIONS", default_value_t = 1024)]
    max_connections: usize,
    /// TLS 握手超时秒数。
    #[arg(
        long,
        env = "REMOTEOPS_TLS_HANDSHAKE_TIMEOUT_SECONDS",
        default_value_t = 10
    )]
    tls_handshake_timeout_seconds: u64,
    /// 受管门户连接失联后的自动回收宽限秒数（允许范围 60～600 秒）。
    #[arg(
        long,
        env = "REMOTEOPS_PORTAL_DISCONNECT_GRACE_SECONDS",
        default_value_t = relay::DEFAULT_PORTAL_DISCONNECT_GRACE_SECONDS,
        value_parser = clap::value_parser!(u64).range(
            relay::MIN_PORTAL_DISCONNECT_GRACE_SECONDS..=relay::MAX_PORTAL_DISCONNECT_GRACE_SECONDS
        )
    )]
    portal_disconnect_grace_seconds: u64,
    /// 人工 Controller 使用的独立认证令牌。
    #[arg(
        long,
        env = "REMOTEOPS_HUMAN_CONTROLLER_TOKEN",
        default_value = "",
        hide_env_values = true
    )]
    human_controller_token: String,
    /// 旧 MCP 共享认证令牌；是否允许接入由后台开关控制，新安装请使用设置码或文件。
    #[arg(
        long,
        env = "REMOTEOPS_AI_CONTROLLER_TOKEN",
        default_value = "",
        hide_env_values = true
    )]
    ai_controller_token: String,
    /// 此 Relay 部署允许接入的唯一 Controller Owner。
    #[arg(long, env = "REMOTEOPS_CONTROLLER_OWNER_ID")]
    controller_owner_id: ControllerOwnerId,
    /// Web 管理服务独立认证令牌。
    #[arg(long, env = "REMOTEOPS_ADMIN_TOKEN", hide_env_values = true)]
    admin_token: Option<String>,
    /// Web 管理页面登录用户名。
    #[arg(long, env = "REMOTEOPS_ADMIN_USERNAME")]
    admin_username: Option<String>,
    /// Web 管理页面登录密码。
    #[arg(long, env = "REMOTEOPS_ADMIN_PASSWORD", hide_env_values = true)]
    admin_password: Option<String>,
    /// 是否为管理 Session Cookie 添加 Secure 属性。
    #[arg(long, env = "REMOTEOPS_ADMIN_COOKIE_SECURE", default_value_t = true)]
    admin_cookie_secure: bool,
    /// 使用 `REMOTEOPS_ADMIN_PASSWORD` 覆盖状态文件中的管理密码哈希。
    #[arg(
        long,
        env = "REMOTEOPS_ADMIN_PASSWORD_FORCE_RESET",
        default_value_t = false
    )]
    admin_password_force_reset: bool,
}

#[tokio::main]
#[allow(clippy::too_many_lines)]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    validate_controller_tokens(&args.human_controller_token, &args.ai_controller_token)?;
    admin_credentials::settings(
        args.admin_token.as_deref(),
        args.admin_password.as_deref(),
        &args.human_controller_token,
        &args.ai_controller_token,
    )
    .map_err(anyhow::Error::msg)?;
    if !args.ai_controller_token.is_empty() {
        eprintln!(
            "已配置旧 AI Token；接入由后台“允许旧 Token 客户端接入”开关控制，新安装请使用设置码或设置文件。"
        );
    }
    if args.controller_owner_id.as_uuid().is_nil() {
        anyhow::bail!("Controller Owner ID 不能使用全零 UUID");
    }
    if !(relay::MIN_PORTAL_DISCONNECT_GRACE_SECONDS..=relay::MAX_PORTAL_DISCONNECT_GRACE_SECONDS)
        .contains(&args.portal_disconnect_grace_seconds)
    {
        anyhow::bail!(
            "REMOTEOPS_PORTAL_DISCONNECT_GRACE_SECONDS 必须在 {}～{} 秒之间",
            relay::MIN_PORTAL_DISCONNECT_GRACE_SECONDS,
            relay::MAX_PORTAL_DISCONNECT_GRACE_SECONDS
        );
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("remoteops_relay=info")),
        )
        .with_target(false)
        .compact()
        .init();

    ensure_certificate(&args.tls_cert, &args.tls_key, &args.tls_sans)?;
    let tls = load_server_config(&args.tls_cert, &args.tls_key).with_context(|| {
        format!(
            "无法加载 Relay TLS 证书 {} 和私钥 {}",
            args.tls_cert.display(),
            args.tls_key.display()
        )
    })?;
    let listener = TcpListener::bind(&args.bind)
        .await
        .with_context(|| format!("无法监听 {}", args.bind))?;
    let health_listener = TcpListener::bind(&args.health_bind)
        .await
        .with_context(|| format!("无法监听健康检查 {}", args.health_bind))?;

    let lease_lifetime = args.lease_seconds.map_or_else(
        || Duration::minutes(args.lease_minutes.max(1)),
        |seconds| Duration::seconds(i64::try_from(seconds.max(1)).unwrap_or(i64::MAX)),
    );
    let optional_config =
        |specified: Option<PathBuf>, filename: &str| -> anyhow::Result<Option<PathBuf>> {
            if specified.is_some() {
                return Ok(specified);
            }
            let adjacent = args.state_file.with_file_name(filename);
            Ok(adjacent.try_exists()?.then_some(adjacent))
        };
    let issuer = optional_config(args.turn_config, "turn-issuer.json")?
        .as_deref()
        .map(turn::Issuer::load)
        .transpose()?;
    let catalog_path = args
        .release_catalog
        .clone()
        .unwrap_or_else(|| args.state_file.with_file_name("release-catalog.json"));
    let catalog = optional_config(args.release_catalog, "release-catalog.json")?
        .as_ref()
        .map(|path| -> anyhow::Result<_> {
            anyhow::ensure!(
                std::fs::metadata(path)?.len() <= 131_072,
                "版本目录文件过大"
            );
            let catalog: remoteops_protocol::release::ReleaseCatalog =
                serde_json::from_slice(&std::fs::read(path)?)?;
            catalog.validate().map_err(anyhow::Error::msg)?;
            Ok(catalog)
        })
        .transpose()
        .context("读取已发布版本目录失败")?;
    let relay = Arc::new(
        Relay::new_with_state_path(
            lease_lifetime,
            args.heartbeat_seconds,
            args.controller_owner_id,
            args.human_controller_token,
            args.ai_controller_token,
            &args.state_file,
        )
        .with_context(|| {
            format!(
                "无法加载或初始化 Relay 状态文件 {}",
                args.state_file.display()
            )
        })?
        .with_release_catalog_path(Some(catalog_path), catalog)
        .with_portal_disconnect_grace(time::Duration::from_secs(
            args.portal_disconnect_grace_seconds,
        ))
        .with_turn(issuer),
    );
    relay
        .initialize_admin_password(
            args.admin_password.as_deref(),
            args.admin_password_force_reset,
        )
        .await
        .context("无法初始化 Relay 管理页面密码")?;
    tokio::spawn(health_server(health_listener));
    let admin_token = args.admin_token.filter(|token| !token.is_empty());
    let admin_username = args.admin_username.filter(|value| !value.is_empty());
    let admin_password = args.admin_password.filter(|value| !value.is_empty());
    if admin_token.is_some() || (admin_username.is_some() && admin_password.is_some()) {
        let admin_listener = TcpListener::bind(&args.admin_bind)
            .await
            .with_context(|| format!("无法监听管理服务 {}", args.admin_bind))?;
        let admin_relay = relay.clone();
        tokio::spawn(async move {
            if let Err(error) = admin::serve(
                admin_listener,
                admin_relay,
                admin_token,
                admin_username,
                admin_password,
                args.admin_cookie_secure,
            )
            .await
            {
                error!(error = %error, "管理服务异常结束");
            }
        });
        info!(admin_bind = %args.admin_bind, "RemoteOps Relay 管理服务已启动");
    } else {
        warn!("未配置管理页面用户名密码或 REMOTEOPS_ADMIN_TOKEN，管理服务未启动");
    }
    relay.clone().spawn_cleanup();
    let connection_slots = Arc::new(Semaphore::new(args.max_connections.max(1)));
    let tls_handshake_timeout =
        time::Duration::from_secs(args.tls_handshake_timeout_seconds.max(1));

    info!(
        bind = %args.bind,
        health_bind = %args.health_bind,
        state_file = %args.state_file.display(),
        "RemoteOps Relay 已启动"
    );
    let shutdown = wait_for_shutdown_signal();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            result = listener.accept() => {
                let (stream, peer) = match result {
                    Ok(connection) => connection,
                    Err(error) => {
                        error!(%error, "Relay 接受连接失败");
                        time::sleep(time::Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let relay = relay.clone();
                let tls = tls.clone();
                let Ok(connection_slot) = connection_slots.clone().try_acquire_owned() else {
                    warn!(%peer, "Relay 连接数已达到上限，拒绝新连接");
                    continue;
                };
                tokio::spawn(async move {
                    let _connection_slot = connection_slot;
                    match time::timeout(
                        tls_handshake_timeout,
                        remoteops_protocol::accept_tls(stream, &tls),
                    )
                    .await
                    {
                        Ok(Ok(stream)) => {
                            if let Err(error) = relay.handle_client_from(stream, Some(peer.ip())).await {
                                error!(%peer, error = %error, "客户端连接异常结束");
                            }
                        }
                        Ok(Err(error)) => {
                            error!(%peer, error = %error, "TLS 握手失败");
                        }
                        Err(_) => warn!(%peer, "TLS 握手超时"),
                    }
                });
            }
            () = &mut shutdown => {
                info!("RemoteOps Relay 收到停止信号");
                break;
            }
        }
    }
    Ok(())
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        let Ok(mut terminate) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        else {
            let _ = tokio::signal::ctrl_c().await;
            return;
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn validate_controller_tokens(human: &str, legacy_ai: &str) -> anyhow::Result<()> {
    const MINIMUM_TOKEN_BYTES: usize = 32;
    if !human.is_empty() && human.len() < MINIMUM_TOKEN_BYTES {
        anyhow::bail!("人工 Controller 认证令牌必须至少包含 {MINIMUM_TOKEN_BYTES} 个字节");
    }
    if !legacy_ai.is_empty() && legacy_ai.len() < MINIMUM_TOKEN_BYTES {
        anyhow::bail!("旧 AI Token 必须至少包含 {MINIMUM_TOKEN_BYTES} 个字节，或留空禁用该凭据");
    }
    if !human.is_empty() && human == legacy_ai {
        anyhow::bail!("人工 Controller 令牌不得与旧 AI Token 相同，请轮换人工令牌");
    }
    Ok(())
}

fn ensure_certificate(
    certificate_path: &std::path::Path,
    private_key_path: &std::path::Path,
    subject_alt_names: &[String],
) -> anyhow::Result<()> {
    match (certificate_path.exists(), private_key_path.exists()) {
        (true, true) => return Ok(()),
        (true, false) | (false, true) => {
            anyhow::bail!("TLS 证书和私钥必须同时存在或同时缺失");
        }
        (false, false) => {}
    }
    let certificate_parent = certificate_path
        .parent()
        .context("TLS 证书路径缺少父目录")?;
    let key_parent = private_key_path
        .parent()
        .context("TLS 私钥路径缺少父目录")?;
    std::fs::create_dir_all(certificate_parent)?;
    std::fs::create_dir_all(key_parent)?;
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(subject_alt_names.to_vec())
            .context("生成 Relay 自签名证书失败")?;
    std::fs::write(certificate_path, cert.pem())?;
    std::fs::write(private_key_path, signing_key.serialize_pem())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(private_key_path, std::fs::Permissions::from_mode(0o600))?;
    }
    info!(
        certificate = %certificate_path.display(),
        "已生成 Relay 自签名证书；首次配发 Agent 时必须复制并固定信任该证书"
    );
    Ok(())
}

async fn health_server(listener: TcpListener) {
    let slots = Arc::new(Semaphore::new(HEALTH_MAX_CONNECTIONS));
    loop {
        let (mut stream, _peer) = match listener.accept().await {
            Ok(connection) => connection,
            Err(error) => {
                warn!(%error, "Relay 健康检查服务接受连接失败");
                time::sleep(time::Duration::from_millis(50)).await;
                continue;
            }
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let _slot = slot;
            let mut request = [0_u8; 1024];
            let _ = time::timeout(HEALTH_IO_TIMEOUT, stream.read(&mut request)).await;
            let response =
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
            let _ = time::timeout(HEALTH_IO_TIMEOUT, stream.write_all(response)).await;
            let _ = time::timeout(HEALTH_IO_TIMEOUT, stream.shutdown()).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{Args, validate_controller_tokens};
    use clap::Parser;

    #[test]
    fn human_controller_token_must_remain_strong() {
        assert!(validate_controller_tokens("", "").is_ok());
        assert!(validate_controller_tokens("short", "").is_err());
        let human = "human-controller-token-at-least-32-bytes";
        assert!(validate_controller_tokens(human, human).is_err());
        assert!(validate_controller_tokens(human, "").is_ok());
        assert!(validate_controller_tokens(human, "short").is_err());
        assert!(
            validate_controller_tokens(human, "legacy-ai-controller-token-at-least-32-bytes")
                .is_ok()
        );
    }

    #[test]
    fn portal_disconnect_grace_seconds_enforces_bounds() {
        let owner_id = super::ControllerOwnerId::new().to_string();
        let default_args =
            Args::try_parse_from(["remoteops-relay", "--controller-owner-id", &owner_id]).unwrap();
        assert_eq!(default_args.portal_disconnect_grace_seconds, 90);
        let min_args = Args::try_parse_from([
            "remoteops-relay",
            "--controller-owner-id",
            &owner_id,
            "--portal-disconnect-grace-seconds",
            "60",
        ])
        .unwrap();
        assert_eq!(min_args.portal_disconnect_grace_seconds, 60);
        let max_args = Args::try_parse_from([
            "remoteops-relay",
            "--controller-owner-id",
            &owner_id,
            "--portal-disconnect-grace-seconds",
            "600",
        ])
        .unwrap();
        assert_eq!(max_args.portal_disconnect_grace_seconds, 600);
        assert!(
            Args::try_parse_from([
                "remoteops-relay",
                "--controller-owner-id",
                &owner_id,
                "--portal-disconnect-grace-seconds",
                "59",
            ])
            .is_err()
        );
        assert!(
            Args::try_parse_from([
                "remoteops-relay",
                "--controller-owner-id",
                &owner_id,
                "--portal-disconnect-grace-seconds",
                "601",
            ])
            .is_err()
        );
    }
}
