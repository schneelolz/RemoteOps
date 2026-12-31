//! 基于纯 Rust `russh` 的原生 SSH 引擎（主机指纹扫描、内存直达认证、Linux `exec` 与交换机 PTY 自动翻页）。
//!
//! 安全约定：
//! - 严禁调用外部 `plink`、`ssh`、`ssh-keyscan` 或 `askpass` 子进程；
//! - 密码通过 `Zeroizing<String>` 直接在当前进程内存中认证，不经过命令行、环境变量、命名管道或磁盘；
//! - SSH 握手阶段必须先核验 Agent 专用 `known_hosts` 中已固定的主机公钥；未固定或指纹不匹配时立即断连，绝不发送认证凭据；
//! - 仅当对端在命令执行前通过协议级 `ChannelFailure` 明确拒绝 `exec` 时，才在同一已认证会话上切换交互式 PTY Shell，已开始执行的命令绝不重放。

use super::{
    BASE64, CommandOutputChunk, CommandResult, DeviceError, Digest, MAX_COMMAND_OUTPUT_BYTES,
    Sha256, SshExecutionDetails, SshHostKeyScan, SshScanDiagnostics, known_hosts_target,
};
use base64::Engine as _;
use regex::Regex;
use russh::client::{self, KeyboardInteractiveAuthResponse};
use russh::keys::ssh_key::{Algorithm, EcdsaCurve, HashAlg};
use russh::keys::{PrivateKeyWithHashAlg, PublicKey, load_secret_key};
use russh::{Channel, ChannelMsg, Preferred, cipher, compression, kex, mac};
use std::borrow::Cow;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::mpsc;
use zeroize::Zeroizing;

/// 原生 SSH 后端标识。
pub(crate) const NATIVE_SSH_BACKEND: &str = "native_russh";

/// 单条固定主机密钥记录。
#[derive(Debug, Clone, PartialEq, Eq)]
struct PinnedHostKey {
    algorithm: String,
    sha256: String,
}

/// 严格主机密钥校验器（永远开启校验，不提供跳过模式）。
#[derive(Debug, Clone)]
pub(crate) struct HostKeyVerifier {
    target_label: String,
    pinned_keys: Vec<PinnedHostKey>,
}

#[derive(Debug, Clone)]
enum HostKeyRejection {
    Untrusted {
        target: String,
        algorithm: String,
        fingerprint: String,
    },
    Mismatch {
        target: String,
        algorithm: String,
        fingerprint: String,
    },
    CertificateUnsupported,
}

impl HostKeyVerifier {
    /// 从 Agent 专用 `known_hosts` 文件加载目标主机的精确固定公钥。
    pub(crate) fn from_known_hosts_file(
        path: &Path,
        host: &str,
        port: u16,
    ) -> Result<Self, DeviceError> {
        let text = std::fs::read_to_string(path)
            .map_err(|_| DeviceError::Operation("无法读取 SSH 主机信任文件".to_owned()))?;
        Self::from_known_hosts_text(&text, host, port)
    }

    pub(crate) fn from_known_hosts_text(
        text: &str,
        host: &str,
        port: u16,
    ) -> Result<Self, DeviceError> {
        let target = known_hosts_target(host, port);
        let mut pinned = Vec::new();
        for line in text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
        {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.first().is_some_and(|first| first.starts_with('@')) {
                if fields.len() >= 2 && fields[1].split(',').any(|entry| entry == target) {
                    return Err(DeviceError::Ssh {
                        backend: NATIVE_SSH_BACKEND,
                        category: "hostkey",
                    });
                }
                continue;
            }
            if fields.len() < 3 || !fields[0].split(',').any(|entry| entry == target) {
                continue;
            }
            if fields[0].contains(['*', '?', '!']) {
                return Err(DeviceError::Ssh {
                    backend: NATIVE_SSH_BACKEND,
                    category: "hostkey",
                });
            }
            let Ok(blob) = BASE64.decode(fields[2]) else {
                continue;
            };
            let Some(alg_len) = blob
                .get(..4)
                .and_then(|raw| <[u8; 4]>::try_from(raw).ok())
                .map(u32::from_be_bytes)
                .and_then(|len| usize::try_from(len).ok())
            else {
                continue;
            };
            if alg_len == 0
                || blob.get(4..4_usize.saturating_add(alg_len)) != Some(fields[1].as_bytes())
                || blob.len() <= 4_usize.saturating_add(alg_len)
            {
                continue;
            }
            let fp = format!(
                "SHA256:{}",
                base64::engine::general_purpose::STANDARD_NO_PAD.encode(Sha256::digest(&blob))
            );
            let item = PinnedHostKey {
                algorithm: fields[1].to_owned(),
                sha256: fp,
            };
            if !pinned.contains(&item) {
                pinned.push(item);
            }
        }
        Ok(Self {
            target_label: target,
            pinned_keys: pinned,
        })
    }

    fn verify_public_key(&self, key: &PublicKey) -> Result<(), HostKeyRejection> {
        let algorithm = key.algorithm().as_str().to_owned();
        let raw_fp = key.fingerprint(HashAlg::Sha256).to_string();
        let fingerprint = normalize_sha256_fp(&raw_fp).unwrap_or(raw_fp);
        if self.pinned_keys.is_empty() {
            return Err(HostKeyRejection::Untrusted {
                target: self.target_label.clone(),
                algorithm,
                fingerprint,
            });
        }
        let matched = self.pinned_keys.iter().any(|item| {
            item.algorithm.eq_ignore_ascii_case(&algorithm) && item.sha256 == fingerprint
        });
        if matched {
            Ok(())
        } else {
            Err(HostKeyRejection::Mismatch {
                target: self.target_label.clone(),
                algorithm,
                fingerprint,
            })
        }
    }
}

fn normalize_sha256_fp(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("SHA256:")
        .or_else(|| trimmed.strip_prefix("sha256:"))?;
    let clean = rest.trim_end_matches('=');
    (!clean.is_empty()).then(|| format!("SHA256:{clean}"))
}

/// 面向 Linux 服务器与华为/H3C/锐捷等老旧网络设备优化的 SSH 算法偏好。
///
/// 将 RSA 排在 ECDSA P-521 之前，主动绕开部分华为 VRP 交换机 ECDSA P-521 签名多余前导 `0x00` 编码缺陷。
pub(crate) fn network_device_preferred(key_algos: Vec<Algorithm>) -> Preferred {
    Preferred {
        kex: Cow::Borrowed(&[
            kex::CURVE25519,
            kex::CURVE25519_PRE_RFC_8731,
            kex::ECDH_SHA2_NISTP256,
            kex::ECDH_SHA2_NISTP384,
            kex::ECDH_SHA2_NISTP521,
            kex::DH_GEX_SHA256,
            kex::DH_G14_SHA256,
            kex::DH_GEX_SHA1,
            kex::DH_G14_SHA1,
            kex::DH_G1_SHA1,
            kex::EXTENSION_SUPPORT_AS_CLIENT,
        ]),
        host_key_certificates: Cow::Borrowed(&[]),
        key: Cow::Owned(key_algos),
        cipher: Cow::Borrowed(&[
            cipher::AES_256_CTR,
            cipher::AES_128_CTR,
            cipher::AES_256_GCM,
            cipher::AES_128_GCM,
            cipher::CHACHA20_POLY1305,
            cipher::AES_192_CTR,
            cipher::AES_256_CBC,
            cipher::AES_128_CBC,
        ]),
        mac: Cow::Borrowed(&[
            mac::HMAC_SHA256,
            mac::HMAC_SHA512,
            mac::HMAC_SHA256_ETM,
            mac::HMAC_SHA512_ETM,
            mac::HMAC_SHA1,
        ]),
        compression: Cow::Borrowed(&[compression::NONE, compression::ZLIB]),
    }
}

fn default_key_algorithms() -> Vec<Algorithm> {
    vec![
        Algorithm::Ed25519,
        Algorithm::Rsa {
            hash: Some(HashAlg::Sha512),
        },
        Algorithm::Rsa {
            hash: Some(HashAlg::Sha256),
        },
        Algorithm::Rsa { hash: None },
        Algorithm::Ecdsa {
            curve: EcdsaCurve::NistP256,
        },
        Algorithm::Ecdsa {
            curve: EcdsaCurve::NistP384,
        },
        Algorithm::Ecdsa {
            curve: EcdsaCurve::NistP521,
        },
    ]
}

struct VerifiedClientHandler {
    verifier: HostKeyVerifier,
    rejection: Arc<Mutex<Option<HostKeyRejection>>>,
    negotiated_alg: Arc<Mutex<Option<String>>>,
}

impl client::Handler for VerifiedClientHandler {
    type Error = russh::Error;

    fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> impl std::future::Future<Output = Result<bool, Self::Error>> {
        let russh::keys::PublicKeyOrCertificate::PublicKey { key, .. } = server_public_key else {
            if let Ok(mut guard) = self.rejection.lock() {
                *guard = Some(HostKeyRejection::CertificateUnsupported);
            }
            return std::future::ready(Ok(false));
        };
        let decision = match self.verifier.verify_public_key(key) {
            Ok(()) => {
                if let Ok(mut guard) = self.negotiated_alg.lock() {
                    *guard = Some(key.algorithm().as_str().to_owned());
                }
                Ok(true)
            }
            Err(reason) => {
                if let Ok(mut guard) = self.rejection.lock() {
                    *guard = Some(reason);
                }
                Ok(false)
            }
        };
        std::future::ready(decision)
    }
}

type CapturedHostKey = Arc<Mutex<Option<(String, Vec<u8>)>>>;

struct ScanClientHandler {
    captured: CapturedHostKey,
}

impl client::Handler for ScanClientHandler {
    type Error = russh::Error;

    fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> impl std::future::Future<Output = Result<bool, Self::Error>> {
        if let russh::keys::PublicKeyOrCertificate::PublicKey { key, .. } = server_public_key
            && let Ok(blob) = key.to_bytes()
            && let Ok(mut guard) = self.captured.lock()
        {
            *guard = Some((key.algorithm().as_str().to_owned(), blob));
        }
        // 扫描只抓取公钥即中止握手，绝不进入身份认证或写入信任。
        std::future::ready(Ok(false))
    }
}

/// 纯 Rust 原生 SSH 主机密钥扫描；按算法族探测但不认证、不写信任库。
///
/// # Errors
/// 目标不可达、超时或未返回任何合法主机公钥时返回脱敏扫描错误。
#[allow(clippy::too_many_lines)]
pub(crate) async fn scan_host_keys_native(
    host: &str,
    port: u16,
    deadline: tokio::time::Instant,
) -> Result<SshHostKeyScan, DeviceError> {
    let target = known_hosts_target(host, port);
    let probe_groups: [Vec<Algorithm>; 3] = [
        vec![Algorithm::Ed25519],
        vec![
            Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP256,
            },
            Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP384,
            },
            Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP521,
            },
        ],
        vec![
            Algorithm::Rsa {
                hash: Some(HashAlg::Sha512),
            },
            Algorithm::Rsa {
                hash: Some(HashAlg::Sha256),
            },
            Algorithm::Rsa { hash: None },
        ],
    ];

    let mut entries = Vec::new();
    let mut fingerprints = Vec::new();
    let mut any_tcp_connected = false;
    let mut last_error = String::new();

    for group in probe_groups {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            if entries.is_empty() {
                return Err(DeviceError::SshScan {
                    category: "timeout",
                    exit_code: None,
                    stderr: last_error,
                });
            }
            break;
        }
        let probe_budget = remaining.min(Duration::from_secs(5));
        let stream =
            match tokio::time::timeout(probe_budget, tokio::net::TcpStream::connect((host, port)))
                .await
            {
                Ok(Ok(stream)) => {
                    any_tcp_connected = true;
                    stream
                }
                Ok(Err(error)) => {
                    last_error = sanitize_scan_diagnostic(&error.to_string(), host);
                    if !any_tcp_connected {
                        // 目标 TCP 端口不可达或拒绝连接时直接结束，避免无谓重连。
                        break;
                    }
                    continue;
                }
                Err(_) => {
                    "TCP 连接超时".clone_into(&mut last_error);
                    if !any_tcp_connected {
                        return Err(DeviceError::SshScan {
                            category: "timeout",
                            exit_code: None,
                            stderr: last_error,
                        });
                    }
                    break;
                }
            };

        let captured = Arc::new(Mutex::new(None));
        let handler = ScanClientHandler {
            captured: Arc::clone(&captured),
        };
        let mut config = client::Config::default();
        config.preferred = network_device_preferred(group);
        config.inactivity_timeout = Some(probe_budget);
        config.nodelay = true;
        let kex_budget = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(Duration::from_secs(5));
        if kex_budget.is_zero() {
            break;
        }
        let connect_result = tokio::time::timeout(
            kex_budget,
            client::connect_stream(Arc::new(config), stream, handler),
        )
        .await;
        if let Ok(Err(error)) = connect_result
            && captured.lock().ok().and_then(|g| g.clone()).is_none()
        {
            last_error = sanitize_scan_diagnostic(&error.to_string(), host);
        }
        if let Some((alg, blob)) = captured.lock().ok().and_then(|mut g| g.take()) {
            let fp = format!(
                "{alg} SHA256:{}",
                base64::engine::general_purpose::STANDARD_NO_PAD.encode(Sha256::digest(&blob))
            );
            if !fingerprints.contains(&fp) {
                fingerprints.push(fp);
                entries.push(format!("{target} {alg} {}", BASE64.encode(&blob)));
            }
        }
    }

    if entries.is_empty() {
        let category = if any_tcp_connected {
            "no_host_key"
        } else {
            "spawn_or_io"
        };
        return Err(DeviceError::SshScan {
            category,
            exit_code: None,
            stderr: last_error,
        });
    }

    Ok(SshHostKeyScan {
        host: host.to_owned(),
        port,
        entries,
        fingerprints,
        diagnostics: Some(SshScanDiagnostics {
            backend: NATIVE_SSH_BACKEND,
            version: None,
            exit_code: Some(0),
            stderr: String::new(),
        }),
    })
}

fn sanitize_scan_diagnostic(text: &str, host: &str) -> String {
    text.replace(host, "[target]")
        .chars()
        .filter(|character| !character.is_control() || *character == '\n')
        .take(512)
        .collect()
}

/// 纯 Rust 原生 SSH 命令执行参数。
pub(crate) struct NativeSshParams<'a> {
    pub(crate) host: &'a str,
    pub(crate) port: u16,
    pub(crate) username: &'a str,
    pub(crate) password: Option<Zeroizing<String>>,
    pub(crate) identity_file: Option<&'a Path>,
    pub(crate) known_hosts_file: &'a Path,
    pub(crate) command: &'a str,
    pub(crate) timeout_seconds: u64,
}

enum ExecAttempt {
    Completed(CommandResult),
    RejectedBeforeRun,
}

/// 通过纯 Rust `russh` 在当前进程内完成 SSH 握手、强指纹校验、认证和命令执行。
///
/// 先尝试标准 `exec(want_reply=true)`；仅当对端在命令运行前显式拒绝 `exec`（`ChannelFailure`）时，
/// 才复用同一已认证会话切换交互式 PTY Shell（兼容华为 VRP / H3C Comware 自动翻页与脱敏）。
#[allow(clippy::too_many_lines)]
pub(crate) async fn execute_native_ssh(
    params: NativeSshParams<'_>,
    output: mpsc::UnboundedSender<CommandOutputChunk>,
    execution: &mut SshExecutionDetails,
) -> Result<CommandResult, DeviceError> {
    let verifier =
        HostKeyVerifier::from_known_hosts_file(params.known_hosts_file, params.host, params.port)?;
    execution.backend = NATIVE_SSH_BACKEND;
    execution.selection_reason = if params.password.is_some() {
        "native_russh_in_process_password"
    } else if params.identity_file.is_some() {
        "native_russh_in_process_private_key"
    } else {
        "native_russh_in_process"
    };
    execution.execution_mode = "exec_no_pty";

    let overall_timeout = Duration::from_secs(params.timeout_seconds.max(1));
    let deadline = tokio::time::Instant::now() + overall_timeout;
    let connect_timeout = overall_timeout.min(Duration::from_secs(15));

    let _ = output.send(CommandOutputChunk {
        stderr: false,
        text: format!(
            "[RemoteOps SSH 准备] 后端={NATIVE_SSH_BACKEND}；纯 Rust 进程内加密引擎与严格主机指纹校验，尚未确认连接。\n"
        ),
    });

    let rejection = Arc::new(Mutex::new(None));
    let negotiated_alg = Arc::new(Mutex::new(None));
    let handler = VerifiedClientHandler {
        verifier,
        rejection: Arc::clone(&rejection),
        negotiated_alg: Arc::clone(&negotiated_alg),
    };

    let mut config = client::Config::default();
    config.preferred = network_device_preferred(default_key_algorithms());
    config.inactivity_timeout = Some(overall_timeout);
    config.nodelay = true;

    let mut handle = match tokio::time::timeout(
        connect_timeout,
        client::connect(Arc::new(config), (params.host, params.port), handler),
    )
    .await
    {
        Ok(Ok(handle)) => handle,
        Ok(Err(error)) => {
            if let Some(reason) = rejection.lock().ok().and_then(|mut g| g.take()) {
                let message = match reason {
                    HostKeyRejection::Untrusted {
                        target,
                        algorithm,
                        fingerprint,
                    } => format!(
                        "目标 {target} 尚未固定主机密钥（服务端呈现 {algorithm} {fingerprint}），已阻断连接且未发送认证凭据。\n"
                    ),
                    HostKeyRejection::Mismatch {
                        target,
                        algorithm,
                        fingerprint,
                    } => format!(
                        "目标 {target} 主机密钥不匹配（服务端呈现 {algorithm} {fingerprint}），已阻断连接且未发送认证凭据。\n"
                    ),
                    HostKeyRejection::CertificateUnsupported => {
                        "目标呈现不支持的 SSH 证书主机密钥，已阻断连接且未发送认证凭据。\n"
                            .to_owned()
                    }
                };
                let _ = output.send(CommandOutputChunk {
                    stderr: true,
                    text: message,
                });
                return Err(DeviceError::Ssh {
                    backend: NATIVE_SSH_BACKEND,
                    category: "hostkey",
                });
            }
            let _ = output.send(CommandOutputChunk {
                stderr: true,
                text: format!(
                    "SSH 握手或连接失败：{}\n",
                    sanitize_scan_diagnostic(&error.to_string(), params.host)
                ),
            });
            return Err(DeviceError::Ssh {
                backend: NATIVE_SSH_BACKEND,
                category: "connection",
            });
        }
        Err(_) => {
            return Err(DeviceError::Ssh {
                backend: NATIVE_SSH_BACKEND,
                category: "timeout",
            });
        }
    };

    // 身份认证（密码全程留在当前进程 Zeroizing<String> 内存中，零子进程与零磁盘落盘）。
    let auth_timeout = remaining_or_timeout(deadline)?.min(Duration::from_secs(15));
    authenticate_session(
        &mut handle,
        params.username,
        params.password.as_ref(),
        params.identity_file,
        auth_timeout,
        &output,
    )
    .await?;

    // 先尝试标准 SSH exec（want_reply = true）。
    let exec_result = run_exec_channel(&mut handle, params.command, deadline, &output).await;
    let final_result = match exec_result {
        Ok(ExecAttempt::Completed(result)) => Ok(result),
        Ok(ExecAttempt::RejectedBeforeRun) => {
            // 仅当对端在命令执行前通过 ChannelFailure 明确拒绝 exec 时，复用已认证会话切入交互式 PTY Shell。
            execution.execution_mode = "pty_shell_auto_paging";
            let _ = output.send(CommandOutputChunk {
                stderr: false,
                text: "[RemoteOps SSH] 对端在执行前拒绝了无 PTY 的 exec 请求，正在复用当前已认证会话切换至交互式 PTY Shell（支持自动翻页）。\n"
                    .to_owned(),
            });
            run_pty_shell_channel(&mut handle, params.command, deadline, &output).await
        }
        Err(error) => Err(error),
    };

    let _ = handle
        .disconnect(russh::Disconnect::ByApplication, "done", "en")
        .await;
    final_result
}

fn remaining_or_timeout(deadline: tokio::time::Instant) -> Result<Duration, DeviceError> {
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(DeviceError::Ssh {
            backend: NATIVE_SSH_BACKEND,
            category: "timeout",
        });
    }
    Ok(remaining)
}

async fn authenticate_session(
    handle: &mut client::Handle<VerifiedClientHandler>,
    username: &str,
    password: Option<&Zeroizing<String>>,
    identity_file: Option<&Path>,
    timeout: Duration,
    output: &mpsc::UnboundedSender<CommandOutputChunk>,
) -> Result<(), DeviceError> {
    if let Some(pwd) = password {
        let res = tokio::time::timeout(
            timeout,
            handle.authenticate_password(username, pwd.as_str()),
        )
        .await
        .map_err(|_| DeviceError::Ssh {
            backend: NATIVE_SSH_BACKEND,
            category: "timeout",
        })?
        .map_err(|_| DeviceError::Ssh {
            backend: NATIVE_SSH_BACKEND,
            category: "authentication",
        })?;
        if res.success() {
            return Ok(());
        }
        // 部分华为/H3C 交换机和堡垒机要求 keyboard-interactive，兼容尝试一次。
        if try_keyboard_interactive(handle, username, pwd.as_str(), timeout).await? {
            return Ok(());
        }
        let _ = output.send(CommandOutputChunk {
            stderr: true,
            text: "SSH 密码认证被目标设备拒绝。\n".to_owned(),
        });
        return Err(DeviceError::Ssh {
            backend: NATIVE_SSH_BACKEND,
            category: "authentication",
        });
    }

    if let Some(key_path) = identity_file {
        let key = load_secret_key(key_path, None).map_err(|_| {
            DeviceError::InvalidInput("无法加载指定 SSH 私钥文件（格式无效或需要口令）".to_owned())
        })?;
        let hash_alg = if key.algorithm().is_rsa() {
            handle
                .best_supported_rsa_hash()
                .await
                .ok()
                .flatten()
                .flatten()
        } else {
            None
        };
        let res = tokio::time::timeout(
            timeout,
            handle.authenticate_publickey(
                username,
                PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg),
            ),
        )
        .await
        .map_err(|_| DeviceError::Ssh {
            backend: NATIVE_SSH_BACKEND,
            category: "timeout",
        })?
        .map_err(|_| DeviceError::Ssh {
            backend: NATIVE_SSH_BACKEND,
            category: "authentication",
        })?;
        if res.success() {
            return Ok(());
        }
        let _ = output.send(CommandOutputChunk {
            stderr: true,
            text: "SSH 私钥认证被目标设备拒绝。\n".to_owned(),
        });
        return Err(DeviceError::Ssh {
            backend: NATIVE_SSH_BACKEND,
            category: "authentication",
        });
    }

    let res = tokio::time::timeout(timeout, handle.authenticate_none(username))
        .await
        .map_err(|_| DeviceError::Ssh {
            backend: NATIVE_SSH_BACKEND,
            category: "timeout",
        })?
        .map_err(|_| DeviceError::Ssh {
            backend: NATIVE_SSH_BACKEND,
            category: "authentication",
        })?;
    if res.success() {
        return Ok(());
    }
    let _ = output.send(CommandOutputChunk {
        stderr: true,
        text: "SSH 无密码认证被目标设备拒绝（请启用 use_password=true 或提供私钥）。\n".to_owned(),
    });
    Err(DeviceError::Ssh {
        backend: NATIVE_SSH_BACKEND,
        category: "authentication",
    })
}

async fn try_keyboard_interactive(
    handle: &mut client::Handle<VerifiedClientHandler>,
    username: &str,
    password: &str,
    timeout: Duration,
) -> Result<bool, DeviceError> {
    let mut resp = tokio::time::timeout(
        timeout,
        handle.authenticate_keyboard_interactive_start(username, None),
    )
    .await
    .map_err(|_| DeviceError::Ssh {
        backend: NATIVE_SSH_BACKEND,
        category: "timeout",
    })?
    .map_err(|_| DeviceError::Ssh {
        backend: NATIVE_SSH_BACKEND,
        category: "authentication",
    })?;

    for _ in 0..3 {
        match resp {
            KeyboardInteractiveAuthResponse::Success => return Ok(true),
            KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
            KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                let answers: Vec<String> = prompts.iter().map(|_| password.to_owned()).collect();
                resp = tokio::time::timeout(
                    timeout,
                    handle.authenticate_keyboard_interactive_respond(answers),
                )
                .await
                .map_err(|_| DeviceError::Ssh {
                    backend: NATIVE_SSH_BACKEND,
                    category: "timeout",
                })?
                .map_err(|_| DeviceError::Ssh {
                    backend: NATIVE_SSH_BACKEND,
                    category: "authentication",
                })?;
            }
        }
    }
    Ok(false)
}

#[allow(clippy::too_many_lines)]
async fn run_exec_channel(
    handle: &mut client::Handle<VerifiedClientHandler>,
    command: &str,
    deadline: tokio::time::Instant,
    output: &mpsc::UnboundedSender<CommandOutputChunk>,
) -> Result<ExecAttempt, DeviceError> {
    let open_budget = remaining_or_timeout(deadline)?;
    let mut channel = tokio::time::timeout(open_budget, handle.channel_open_session())
        .await
        .map_err(|_| DeviceError::Ssh {
            backend: NATIVE_SSH_BACKEND,
            category: "timeout",
        })?
        .map_err(|_| DeviceError::Ssh {
            backend: NATIVE_SSH_BACKEND,
            category: "exec_unsupported",
        })?;

    let send_budget = remaining_or_timeout(deadline)?;
    tokio::time::timeout(send_budget, channel.exec(true, command.as_bytes()))
        .await
        .map_err(|_| DeviceError::Ssh {
            backend: NATIVE_SSH_BACKEND,
            category: "timeout",
        })?
        .map_err(|_| DeviceError::Ssh {
            backend: NATIVE_SSH_BACKEND,
            category: "exec_unsupported",
        })?;

    let mut exec_accepted = false;
    let mut stdout_bytes = Vec::<u8>::new();
    let mut stderr_bytes = Vec::<u8>::new();
    let mut total_bytes: usize = 0;
    let mut truncated = false;
    let mut omitted_bytes: usize = 0;
    let mut exit_code: Option<i32> = None;

    loop {
        let wait_budget = remaining_or_timeout(deadline)?;
        let msg = tokio::time::timeout(wait_budget, channel.wait())
            .await
            .map_err(|_| DeviceError::Ssh {
                backend: NATIVE_SSH_BACKEND,
                category: "timeout",
            })?;
        match msg {
            Some(ChannelMsg::Success) => {
                exec_accepted = true;
            }
            Some(ChannelMsg::Failure) if !exec_accepted => {
                // 协议级 ChannelFailure：对端在执行任何命令前明确拒绝了 exec。
                let _ = channel.close().await;
                return Ok(ExecAttempt::RejectedBeforeRun);
            }
            Some(ChannelMsg::Data { data }) => {
                exec_accepted = true;
                append_capped_chunk(
                    &mut stdout_bytes,
                    &data,
                    &mut total_bytes,
                    &mut truncated,
                    &mut omitted_bytes,
                );
                let text = redact_device_output(&String::from_utf8_lossy(&data));
                let _ = output.send(CommandOutputChunk {
                    stderr: false,
                    text,
                });
            }
            Some(ChannelMsg::ExtendedData { data, ext }) => {
                exec_accepted = true;
                let is_stderr = ext == 1;
                let target = if is_stderr {
                    &mut stderr_bytes
                } else {
                    &mut stdout_bytes
                };
                append_capped_chunk(
                    target,
                    &data,
                    &mut total_bytes,
                    &mut truncated,
                    &mut omitted_bytes,
                );
                let text = redact_device_output(&String::from_utf8_lossy(&data));
                let _ = output.send(CommandOutputChunk {
                    stderr: is_stderr,
                    text,
                });
            }
            Some(ChannelMsg::ExitStatus { exit_status }) => {
                exec_accepted = true;
                exit_code = Some(i32::try_from(exit_status).unwrap_or(1));
            }
            Some(ChannelMsg::ExitSignal { .. }) => {
                exec_accepted = true;
                exit_code = Some(1);
            }
            Some(ChannelMsg::Close) | None => break,
            Some(_) => {}
        }
    }

    let stdout = redact_device_output(&String::from_utf8_lossy(&stdout_bytes));
    let stderr = redact_device_output(&String::from_utf8_lossy(&stderr_bytes));
    Ok(ExecAttempt::Completed(CommandResult {
        exit_code: exit_code.or(Some(0)),
        stdout,
        stderr,
        truncated,
        omitted_bytes,
    }))
}

fn append_capped_chunk(
    buffer: &mut Vec<u8>,
    chunk: &[u8],
    total_bytes: &mut usize,
    truncated: &mut bool,
    omitted_bytes: &mut usize,
) {
    let remaining = MAX_COMMAND_OUTPUT_BYTES.saturating_sub(*total_bytes);
    if remaining >= chunk.len() {
        buffer.extend_from_slice(chunk);
        *total_bytes = total_bytes.saturating_add(chunk.len());
    } else {
        if remaining > 0 {
            buffer.extend_from_slice(&chunk[..remaining]);
            *total_bytes = MAX_COMMAND_OUTPUT_BYTES;
        }
        *truncated = true;
        *omitted_bytes = omitted_bytes.saturating_add(chunk.len() - remaining);
    }
}

async fn run_pty_shell_channel(
    handle: &mut client::Handle<VerifiedClientHandler>,
    command: &str,
    deadline: tokio::time::Instant,
    output: &mpsc::UnboundedSender<CommandOutputChunk>,
) -> Result<CommandResult, DeviceError> {
    let mut channel = tokio::time::timeout(
        remaining_or_timeout(deadline)?,
        handle.channel_open_session(),
    )
    .await
    .map_err(|_| DeviceError::Ssh {
        backend: NATIVE_SSH_BACKEND,
        category: "timeout",
    })?
    .map_err(|_| DeviceError::Ssh {
        backend: NATIVE_SSH_BACKEND,
        category: "exec_unsupported",
    })?;

    tokio::time::timeout(
        remaining_or_timeout(deadline)?,
        channel.request_pty(true, "vt100", 200, 60, 0, 0, &[]),
    )
    .await
    .map_err(|_| DeviceError::Ssh {
        backend: NATIVE_SSH_BACKEND,
        category: "timeout",
    })?
    .map_err(|_| DeviceError::Ssh {
        backend: NATIVE_SSH_BACKEND,
        category: "exec_unsupported",
    })?;

    tokio::time::timeout(remaining_or_timeout(deadline)?, channel.request_shell(true))
        .await
        .map_err(|_| DeviceError::Ssh {
            backend: NATIVE_SSH_BACKEND,
            category: "timeout",
        })?
        .map_err(|_| DeviceError::Ssh {
            backend: NATIVE_SSH_BACKEND,
            category: "exec_unsupported",
        })?;

    // 等待初始登录横幅直到设备输出命令提示符。
    let banner_budget = remaining_or_timeout(deadline)?.min(Duration::from_secs(8));
    let _ = read_pty_until_ready(
        &mut channel,
        Duration::from_millis(1200),
        banner_budget,
        32 * 1024,
        5,
    )
    .await;

    // 发送命令并自动处理分页（---- More ----）与提示符检测。
    let wire = format!("{}\r", command.trim());
    tokio::time::timeout(
        remaining_or_timeout(deadline)?,
        channel.data(wire.as_bytes()),
    )
    .await
    .map_err(|_| DeviceError::Ssh {
        backend: NATIVE_SSH_BACKEND,
        category: "timeout",
    })?
    .map_err(|_| DeviceError::Ssh {
        backend: NATIVE_SSH_BACKEND,
        category: "spawn_or_io",
    })?;

    let cmd_budget = remaining_or_timeout(deadline)?;
    let outcome = read_pty_until_ready(
        &mut channel,
        Duration::from_millis(2500),
        cmd_budget,
        512 * 1024,
        80,
    )
    .await;
    let _ = channel.eof().await;
    let _ = channel.close().await;

    let cleaned = clean_paging_artifacts(&strip_terminal_escapes(&outcome.raw_text));
    let error_line = detect_device_error(&cleaned);
    let redacted = redact_device_output(&cleaned);
    if !redacted.is_empty() {
        let _ = output.send(CommandOutputChunk {
            stderr: false,
            text: redacted.clone(),
        });
    }

    let exit_code = if error_line.is_some() || outcome.timed_out {
        Some(1)
    } else {
        Some(0)
    };
    let stderr = error_line.unwrap_or_default();
    Ok(CommandResult {
        exit_code,
        stdout: redacted,
        stderr,
        truncated: outcome.truncated,
        omitted_bytes: outcome.omitted_bytes,
    })
}

struct PtyReadOutcome {
    raw_text: String,
    truncated: bool,
    omitted_bytes: usize,
    timed_out: bool,
}

async fn read_pty_until_ready(
    channel: &mut Channel<client::Msg>,
    idle_timeout: Duration,
    overall_timeout: Duration,
    max_bytes: usize,
    max_pages: u16,
) -> PtyReadOutcome {
    let deadline = tokio::time::Instant::now() + overall_timeout;
    let mut buf = Vec::<u8>::with_capacity(4096);
    let mut pages: u16 = 0;
    let mut last_more_offset: usize = 0;
    let mut truncated = false;
    let mut omitted_bytes: usize = 0;

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return PtyReadOutcome {
                raw_text: String::from_utf8_lossy(&buf).into_owned(),
                truncated,
                omitted_bytes,
                timed_out: true,
            };
        }
        let wait_for = idle_timeout.min(deadline.saturating_duration_since(now));
        match tokio::time::timeout(wait_for, channel.wait()).await {
            Ok(Some(ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. })) => {
                if buf.len().saturating_add(data.len()) > max_bytes {
                    let allow = max_bytes.saturating_sub(buf.len());
                    if allow > 0 {
                        buf.extend_from_slice(&data[..allow]);
                    }
                    truncated = true;
                    omitted_bytes = omitted_bytes.saturating_add(data.len() - allow);
                    return PtyReadOutcome {
                        raw_text: String::from_utf8_lossy(&buf).into_owned(),
                        truncated,
                        omitted_bytes,
                        timed_out: false,
                    };
                }
                buf.extend_from_slice(&data);
                let text = String::from_utf8_lossy(&buf);
                let clean = strip_terminal_escapes(&text);

                if buf.len() > last_more_offset && is_more_prompt(&clean) && pages < max_pages {
                    pages = pages.saturating_add(1);
                    last_more_offset = buf.len();
                    let _ = channel.data(&b" "[..]).await;
                    continue;
                }
                if is_command_prompt(&clean) {
                    return PtyReadOutcome {
                        raw_text: text.into_owned(),
                        truncated,
                        omitted_bytes,
                        timed_out: false,
                    };
                }
            }
            Ok(Some(ChannelMsg::Eof | ChannelMsg::Close) | None) | Err(_) => {
                return PtyReadOutcome {
                    raw_text: String::from_utf8_lossy(&buf).into_owned(),
                    truncated,
                    omitted_bytes,
                    timed_out: false,
                };
            }
            Ok(Some(_)) => {}
        }
    }
}

/// 清理终端输出中的 ANSI/VT100 控制序列与退格覆盖。
pub(crate) fn strip_terminal_escapes(raw: &str) -> String {
    static CSI_RE: OnceLock<Regex> = OnceLock::new();
    let csi = CSI_RE.get_or_init(|| {
        Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07]*\x07|\x1b[()][A-Z0-9]")
            .expect("valid ANSI regex")
    });
    let no_csi = csi.replace_all(raw, "");
    let mut out = String::with_capacity(no_csi.len());
    for ch in no_csi.chars() {
        match ch {
            '\x08' => {
                out.pop();
            }
            '\r' | '\0' => {}
            other => out.push(other),
        }
    }
    out
}

fn is_more_prompt(clean_text: &str) -> bool {
    let trimmed = clean_text.trim_end();
    let tail: String = trimmed
        .chars()
        .rev()
        .take(120)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let lower = tail.to_ascii_lowercase();
    lower.contains("---- more ----")
        || lower.contains("--more--")
        || lower.contains("-- more --")
        || lower.ends_with("more ----")
}

fn is_command_prompt(clean_text: &str) -> bool {
    let Some(last_line) = clean_text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
    else {
        return false;
    };
    is_vrp_prompt_line(last_line)
        || last_line.ends_with('#')
        || last_line.ends_with('$')
        || last_line.ends_with('>')
}

fn is_vrp_prompt_line(line: &str) -> bool {
    static VRP_PROMPT_RE: OnceLock<Regex> = OnceLock::new();
    let re = VRP_PROMPT_RE.get_or_init(|| {
        Regex::new(r"^(?:<[A-Za-z0-9._~/-]{1,64}>|\[[~*]?[A-Za-z0-9._/-]{1,64}\])$")
            .expect("valid VRP prompt regex")
    });
    re.is_match(line.trim())
}

fn detect_device_error(clean_text: &str) -> Option<String> {
    for line in clean_text.lines().map(str::trim) {
        if line.starts_with("Error:")
            || line.contains("Unrecognized command")
            || line.contains("Wrong parameter")
            || line.contains("Incomplete command")
            || line.contains("Too many parameters")
        {
            return Some(line.to_owned());
        }
    }
    None
}

fn clean_paging_artifacts(clean_text: &str) -> String {
    static MORE_RE: OnceLock<Regex> = OnceLock::new();
    let re = MORE_RE.get_or_init(|| {
        Regex::new(r"(?i)[ \t]*-{2,4}[ \t]*more[ \t]*-{2,4}[ \t]*").expect("valid more regex")
    });
    re.replace_all(clean_text, "").into_owned()
}

/// 对交换机或主机输出执行按行敏感信息脱敏，遮盖密文密码、SNMP 团体字和预共享密钥等行。
pub(crate) fn redact_device_output(text: &str) -> String {
    static SENSITIVE_LINE_RE: OnceLock<Regex> = OnceLock::new();
    let re = SENSITIVE_LINE_RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(irreversible-cipher|password\s+cipher|password\s+simple|set\s+authentication\s+password|snmp-agent\s+community|pre-shared-key|shared-key|passphrase)\b",
        )
        .expect("valid sensitive regex")
    });
    if !re.is_match(text) {
        return text.to_owned();
    }
    let has_trailing_newline = text.ends_with('\n');
    let mut out = text
        .lines()
        .map(|line| {
            if re.is_match(line) {
                "[敏感行已遮盖]"
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    if has_trailing_newline {
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh::keys::PrivateKey;
    use russh::server::{self, Auth, ChannelOpenHandle, Msg, Server as _, Session};
    use russh::{ChannelId, Pty};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[derive(Clone, Copy)]
    enum MockMode {
        LinuxExec,
        SwitchPtyOnly,
        KeyboardInteractiveOnly,
    }

    #[derive(Clone)]
    struct MockServer {
        mode: MockMode,
        expected_password: String,
        auth_attempts: Arc<AtomicUsize>,
    }

    struct MockSession {
        mode: MockMode,
        expected_password: String,
        auth_attempts: Arc<AtomicUsize>,
        pty_buf: String,
        awaiting_more: bool,
    }

    impl server::Server for MockServer {
        type Handler = MockSession;

        fn new_client(&mut self, _peer: Option<std::net::SocketAddr>) -> Self::Handler {
            MockSession {
                mode: self.mode,
                expected_password: self.expected_password.clone(),
                auth_attempts: Arc::clone(&self.auth_attempts),
                pty_buf: String::new(),
                awaiting_more: false,
            }
        }
    }

    impl server::Handler for MockSession {
        type Error = russh::Error;

        fn auth_password(
            &mut self,
            user: &str,
            password: &str,
        ) -> impl std::future::Future<Output = Result<Auth, Self::Error>> {
            self.auth_attempts.fetch_add(1, Ordering::SeqCst);
            if matches!(self.mode, MockMode::KeyboardInteractiveOnly) {
                return std::future::ready(Ok(Auth::Reject {
                    proceed_with_methods: Some(russh::MethodSet::from(
                        &[russh::MethodKind::KeyboardInteractive][..],
                    )),
                    partial_success: false,
                }));
            }
            let auth = if user == "ops" && password == self.expected_password {
                Auth::Accept
            } else {
                Auth::reject()
            };
            std::future::ready(Ok(auth))
        }

        fn auth_keyboard_interactive<'a>(
            &'a mut self,
            user: &str,
            _submethods: &str,
            response: Option<server::Response<'a>>,
        ) -> impl std::future::Future<Output = Result<Auth, Self::Error>> {
            self.auth_attempts.fetch_add(1, Ordering::SeqCst);
            let auth = match response {
                None => Auth::Partial {
                    name: Cow::Borrowed("Switch Login"),
                    instructions: Cow::Borrowed("Enter password"),
                    prompts: Cow::Owned(vec![(Cow::Borrowed("Password: "), false)]),
                },
                Some(mut answers) => {
                    let supplied = answers
                        .next()
                        .map(|raw| String::from_utf8_lossy(raw.as_ref()).into_owned())
                        .unwrap_or_default();
                    if user == "ops" && supplied == self.expected_password {
                        Auth::Accept
                    } else {
                        Auth::reject()
                    }
                }
            };
            std::future::ready(Ok(auth))
        }

        async fn channel_open_session(
            &mut self,
            _channel: Channel<Msg>,
            reply: ChannelOpenHandle,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }

        fn exec_request(
            &mut self,
            channel: ChannelId,
            data: &[u8],
            session: &mut Session,
        ) -> impl std::future::Future<Output = Result<(), Self::Error>> {
            let result = (|| -> Result<(), Self::Error> {
                if matches!(self.mode, MockMode::SwitchPtyOnly) {
                    session.channel_failure(channel)?;
                    return Ok(());
                }
                let cmd = String::from_utf8_lossy(data);
                session.channel_success(channel)?;
                if cmd == "fail-cmd" {
                    session.extended_data(channel, 1, &b"err line\n"[..])?;
                    session.exit_status_request(channel, 42)?;
                } else {
                    session.data(channel, format!("exec-ok:{cmd}\n").into_bytes())?;
                    session.exit_status_request(channel, 0)?;
                }
                session.eof(channel)?;
                session.close(channel)?;
                Ok(())
            })();
            std::future::ready(result)
        }

        fn pty_request(
            &mut self,
            channel: ChannelId,
            _term: &str,
            _col_width: u32,
            _row_height: u32,
            _pix_width: u32,
            _pix_height: u32,
            _modes: &[(Pty, u32)],
            session: &mut Session,
        ) -> impl std::future::Future<Output = Result<(), Self::Error>> {
            std::future::ready(session.channel_success(channel))
        }

        fn shell_request(
            &mut self,
            channel: ChannelId,
            session: &mut Session,
        ) -> impl std::future::Future<Output = Result<(), Self::Error>> {
            let result = (|| -> Result<(), Self::Error> {
                session.channel_success(channel)?;
                session.data(
                    channel,
                    &b"Huawei Versatile Routing Platform\r\n<HUAWEI>"[..],
                )?;
                Ok(())
            })();
            std::future::ready(result)
        }

        fn data(
            &mut self,
            channel: ChannelId,
            data: &[u8],
            session: &mut Session,
        ) -> impl std::future::Future<Output = Result<(), Self::Error>> {
            let result = (|| -> Result<(), Self::Error> {
                if self.awaiting_more && data.contains(&b' ') {
                    self.awaiting_more = false;
                    session.data(
                        channel,
                        &b"\x1b[16D                \x1b[16Dpage2-secret-line\r\npassword cipher TopSecretHash123\r\n<HUAWEI>"[..],
                    )?;
                    return Ok(());
                }
                self.pty_buf.push_str(&String::from_utf8_lossy(data));
                if let Some(pos) = self.pty_buf.find('\r') {
                    let cmd = self.pty_buf[..pos].trim().to_owned();
                    self.pty_buf.clear();
                    if cmd == "display version" {
                        self.awaiting_more = true;
                        session.data(channel, &b"VRP Version 8.180\r\n  ---- More ----"[..])?;
                    } else {
                        session.data(
                            channel,
                            &b"Error: Unrecognized command found at '^' position.\r\n<HUAWEI>"[..],
                        )?;
                    }
                }
                Ok(())
            })();
            std::future::ready(result)
        }
    }

    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "remoteops-ssh-native-test-{}",
                remoteops_domain::RequestId::new()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn spawn_mock_ssh(
        mode: MockMode,
        password: &str,
    ) -> (u16, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let host_key = PrivateKey::from(russh::keys::ssh_key::private::Ed25519Keypair::from_seed(
            &[42_u8; 32],
        ));
        let mut cfg = server::Config::default();
        cfg.keys.push(host_key);
        cfg.auth_rejection_time = Duration::from_millis(10);
        cfg.auth_rejection_time_initial = Some(Duration::from_millis(0));
        let cfg = Arc::new(cfg);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let attempts = Arc::new(AtomicUsize::new(0));
        let mut srv = MockServer {
            mode,
            expected_password: password.to_owned(),
            auth_attempts: Arc::clone(&attempts),
        };
        let task = tokio::spawn(async move {
            let _ = srv.run_on_socket(cfg, &listener).await;
        });
        (port, attempts, task)
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn native_scan_and_strict_hostkey_blocks_password_before_auth() {
        let (port, attempts, task) = spawn_mock_ssh(MockMode::LinuxExec, "CorrectPass!").await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let scan = scan_host_keys_native("127.0.0.1", port, deadline)
            .await
            .expect("原生扫描应获取服务器 Ed25519 公钥");
        assert_eq!(scan.key_count(), 1);
        assert!(scan.fingerprints[0].starts_with("ssh-ed25519 SHA256:"));
        assert_eq!(attempts.load(Ordering::SeqCst), 0);

        // 1. 未固定主机指纹时必须直接拦截，服务端收到的认证次数必须严格为 0。
        let dir = TempDir::new();
        let empty_kh = dir.path().join("known_hosts");
        std::fs::write(&empty_kh, "# empty\n").unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut exec = SshExecutionDetails::default();
        let err = execute_native_ssh(
            NativeSshParams {
                host: "127.0.0.1",
                port,
                username: "ops",
                password: Some(Zeroizing::new("CorrectPass!".to_owned())),
                identity_file: None,
                known_hosts_file: &empty_kh,
                command: "uname -a",
                timeout_seconds: 10,
            },
            tx,
            &mut exec,
        )
        .await
        .expect_err("未固定指纹必须拒绝连接");
        assert!(matches!(
            err,
            DeviceError::Ssh {
                backend: "native_russh",
                category: "hostkey"
            }
        ));
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            0,
            "主机指纹未通过前绝不能发送密码认证包"
        );

        // 2. 写入可信指纹后，Linux exec 正常执行并拿到真实输出与退出码。
        std::fs::write(&empty_kh, format!("{}\n", scan.entries.join("\n"))).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut exec = SshExecutionDetails::default();
        let ok = execute_native_ssh(
            NativeSshParams {
                host: "127.0.0.1",
                port,
                username: "ops",
                password: Some(Zeroizing::new("CorrectPass!".to_owned())),
                identity_file: None,
                known_hosts_file: &empty_kh,
                command: "uname -a",
                timeout_seconds: 10,
            },
            tx,
            &mut exec,
        )
        .await
        .expect("可信主机 + 正确密码应执行成功");
        assert_eq!(exec.backend, "native_russh");
        assert_eq!(exec.execution_mode, "exec_no_pty");
        assert_eq!(ok.exit_code, Some(0));
        assert_eq!(ok.stdout, "exec-ok:uname -a\n");

        // 3. 非零退出码与 stderr 透传。
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut exec = SshExecutionDetails::default();
        let nonzero = execute_native_ssh(
            NativeSshParams {
                host: "127.0.0.1",
                port,
                username: "ops",
                password: Some(Zeroizing::new("CorrectPass!".to_owned())),
                identity_file: None,
                known_hosts_file: &empty_kh,
                command: "fail-cmd",
                timeout_seconds: 10,
            },
            tx,
            &mut exec,
        )
        .await
        .expect("非零退出码命令应返回结果");
        assert_eq!(nonzero.exit_code, Some(42));
        assert_eq!(nonzero.stderr, "err line\n");

        // 4. 错误密码被明确归类为 authentication。
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut exec = SshExecutionDetails::default();
        let bad_pw = execute_native_ssh(
            NativeSshParams {
                host: "127.0.0.1",
                port,
                username: "ops",
                password: Some(Zeroizing::new("WrongPass".to_owned())),
                identity_file: None,
                known_hosts_file: &empty_kh,
                command: "uname -a",
                timeout_seconds: 10,
            },
            tx,
            &mut exec,
        )
        .await
        .expect_err("错误密码应拒绝认证");
        assert!(matches!(
            bad_pw,
            DeviceError::Ssh {
                backend: "native_russh",
                category: "authentication"
            }
        ));

        task.abort();
    }

    #[tokio::test]
    async fn switch_exec_rejection_switches_to_pty_with_auto_paging_and_redaction() {
        let (port, _attempts, task) = spawn_mock_ssh(MockMode::SwitchPtyOnly, "SwitchPass#1").await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let scan = scan_host_keys_native("127.0.0.1", port, deadline)
            .await
            .unwrap();
        let dir = TempDir::new();
        let kh = dir.path().join("known_hosts");
        std::fs::write(&kh, format!("{}\n", scan.entries.join("\n"))).unwrap();

        let (tx, _rx) = mpsc::unbounded_channel();
        let mut exec = SshExecutionDetails::default();
        let result = execute_native_ssh(
            NativeSshParams {
                host: "127.0.0.1",
                port,
                username: "ops",
                password: Some(Zeroizing::new("SwitchPass#1".to_owned())),
                identity_file: None,
                known_hosts_file: &kh,
                command: "display version",
                timeout_seconds: 15,
            },
            tx,
            &mut exec,
        )
        .await
        .expect("exec 被拒后应无缝切换 PTY 并自动翻页成功");
        assert_eq!(exec.backend, "native_russh");
        assert_eq!(exec.execution_mode, "pty_shell_auto_paging");
        assert_eq!(result.exit_code, Some(0));
        assert!(result.stdout.contains("VRP Version 8.180"));
        assert!(result.stdout.contains("page2-secret-line"));
        assert!(!result.stdout.contains("---- More ----"));
        assert!(!result.stdout.contains("TopSecretHash123"));
        assert!(result.stdout.contains("[敏感行已遮盖]"));

        // 设备报错行应返回非零退出码。
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut exec = SshExecutionDetails::default();
        let dev_err = execute_native_ssh(
            NativeSshParams {
                host: "127.0.0.1",
                port,
                username: "ops",
                password: Some(Zeroizing::new("SwitchPass#1".to_owned())),
                identity_file: None,
                known_hosts_file: &kh,
                command: "bad command",
                timeout_seconds: 15,
            },
            tx,
            &mut exec,
        )
        .await
        .unwrap();
        assert_eq!(dev_err.exit_code, Some(1));
        assert!(dev_err.stderr.contains("Unrecognized command"));

        task.abort();
    }

    #[tokio::test]
    async fn keyboard_interactive_password_fallback_succeeds() {
        let (port, _attempts, task) =
            spawn_mock_ssh(MockMode::KeyboardInteractiveOnly, "KbdPass99").await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let scan = scan_host_keys_native("127.0.0.1", port, deadline)
            .await
            .unwrap();
        let dir = TempDir::new();
        let kh = dir.path().join("known_hosts");
        std::fs::write(&kh, format!("{}\n", scan.entries.join("\n"))).unwrap();

        let (tx, _rx) = mpsc::unbounded_channel();
        let mut exec = SshExecutionDetails::default();
        let result = execute_native_ssh(
            NativeSshParams {
                host: "127.0.0.1",
                port,
                username: "ops",
                password: Some(Zeroizing::new("KbdPass99".to_owned())),
                identity_file: None,
                known_hosts_file: &kh,
                command: "whoami",
                timeout_seconds: 10,
            },
            tx,
            &mut exec,
        )
        .await
        .expect("keyboard-interactive 认证应兼容成功");
        assert_eq!(result.exit_code, Some(0));
        assert_eq!(result.stdout, "exec-ok:whoami\n");

        task.abort();
    }
}
