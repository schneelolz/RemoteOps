//! 审计文本脱敏和文件哈希。

use std::{
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

use regex::Regex;
use remoteops_domain::{AuditEvent, SessionId};
use sha2::{Digest, Sha256};

/// 日志和审计输出使用的脱敏器。
pub struct Redactor {
    rules: Vec<(Regex, &'static str)>,
}

impl Default for Redactor {
    fn default() -> Self {
        Self {
            rules: vec![
                // 完整 PEM 私钥块。
                (
                    Regex::new(
                        r"(?is)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
                    )
                    .expect("内置脱敏正则必须有效"),
                    "[REDACTED PRIVATE KEY]",
                ),
                // 截断 PEM 私钥：无 END 标记时脱敏到文本尾或下一空白段落。
                (
                    Regex::new(
                        r"(?i)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[^\r\n]*(?:\r?\n[ \t]*[^\s][^\r\n]*)*",
                    )
                    .expect("内置脱敏正则必须有效"),
                    "[REDACTED PRIVATE KEY]",
                ),
                // RemoteOps 专属凭据与设置码。
                (
                    Regex::new(
                        r"\b(?:roc1|roh1|ropp1|rope1|ropr1)\.[A-Za-z0-9._~-]{12,}|\b(?:remoteops-setup-v1|remoteops-human-setup-v1)\.[A-Za-z0-9._~-]{12,}",
                    )
                    .expect("内置脱敏正则必须有效"),
                    "[REDACTED REMOTEOPS TOKEN]",
                ),
                // JWT。
                (
                    Regex::new(
                        r"\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b",
                    )
                    .expect("内置脱敏正则必须有效"),
                    "[REDACTED JWT]",
                ),
                // URI 中的用户名密码或无用户名密码（如 redis://:secret@host:6379）。
                (
                    Regex::new(r"(?i)(://[^:/@\s]*:)([^/@\s]+)(@)")
                        .expect("内置脱敏正则必须有效"),
                    "$1[REDACTED]$3",
                ),
                // JSON 引号键值（覆盖 password/passwd/pwd/api_key/token/secret/client_secret/app_secret 等）。
                (
                    Regex::new(
                        r#"(?i)(["'](?:(?:[a-z0-9_-]*)(?:api[_-]?key|token|password|passwd|passphrase|secret|private[_-]?key)|(?:[a-z0-9_-]*[_-])?pwd|cookie|session)["']\s*:\s*)(?:"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^\s,}\]]+)"#,
                    )
                    .expect("内置脱敏正则必须有效"),
                    r#"$1"[REDACTED]""#,
                ),
                // 非 JSON 的 key=value / key: value 赋值形式。
                (
                    Regex::new(
                        r#"(?i)\b((?:[a-z0-9_-]*[_-])?(?:api[_-]?key|token|password|passwd|passphrase|secret|pwd)|clientsecret|appsecret|cookie|session)\s*[:=]\s*("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^\s,;]+)"#,
                    )
                    .expect("内置脱敏正则必须有效"),
                    "$1=[REDACTED]",
                ),
                // 独立 Bearer 令牌（含 Authorization: Bearer 与单独出现的 Bearer <token>）。
                (
                    Regex::new(r"(?i)\b(bearer)\s+[A-Za-z0-9._~+/=-]+")
                        .expect("内置脱敏正则必须有效"),
                    "$1 [REDACTED]",
                ),
                // sk- 风格密钥。
                (
                    Regex::new(r"(?i)\b(sk-[A-Za-z0-9_-]{12,})\b")
                        .expect("内置脱敏正则必须有效"),
                    "[REDACTED]",
                ),
                // 命令行敏感参数（保留 -pwfile 等路径参数不被误伤）。
                (
                    Regex::new(
                        r#"(?i)(--?(?:password|passwd|passphrase|pw|token|api[_-]?key|secret)|/(?:password|token))(?:\s+|=)("(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^\s,;]+)"#,
                    )
                    .expect("内置脱敏正则必须有效"),
                    "$1 [REDACTED]",
                ),
                // 连接串中常见的敏感键值。
                (
                    Regex::new(
                        r"(?i)\b(AccountKey|SharedAccessSignature|ClientSecret|PrivateKey)\s*=\s*([^;\s]+)",
                    )
                    .expect("内置脱敏正则必须有效"),
                    "$1=[REDACTED]",
                ),
            ],
        }
    }
}

impl Redactor {
    /// 返回脱敏后的文本。
    #[must_use]
    pub fn redact(&self, input: &str) -> String {
        let mut value = input.to_owned();
        for (pattern, replacement) in &self.rules {
            value = pattern.replace_all(&value, *replacement).into_owned();
        }
        value
    }
}

/// 计算字节数组的 SHA-256。
#[must_use]
pub fn sha256_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// 流式计算文件 SHA-256。
///
/// # Errors
///
/// 当文件无法打开或读取时返回底层 I/O 错误。
pub fn sha256_file(path: impl AsRef<Path>) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

/// 返回当前用户范围内的默认审计日志路径。
#[must_use]
pub fn default_audit_log_path() -> PathBuf {
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local_app_data)
            .join("RemoteOps")
            .join("audit.jsonl");
    }
    if let Some(state_home) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(state_home)
            .join("remoteops")
            .join("audit.jsonl");
    }
    if let Some(user_profile) = std::env::var_os("USERPROFILE") {
        return PathBuf::from(user_profile)
            .join(".remoteops")
            .join("audit.jsonl");
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("RemoteOps")
            .join("audit.jsonl");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("remoteops")
            .join("audit.jsonl");
    }
    std::env::temp_dir().join("remoteops").join("audit.jsonl")
}

/// 以 JSON Lines 持久化脱敏审计事件，并支持按会话导出。
pub struct JsonlAuditStore {
    /// 审计源文件路径。
    path: PathBuf,
    /// 写入和导出期间的进程内互斥锁。
    lock: Mutex<()>,
    /// 写入前使用的敏感文本脱敏器。
    redactor: Redactor,
}

impl JsonlAuditStore {
    /// 创建审计存储；文件在首次写入时创建。
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            lock: Mutex::new(()),
            redactor: Redactor::default(),
        }
    }

    /// 返回审计源文件路径。
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 追加一个已经结构化的审计事件，文本字段会再次脱敏。
    ///
    /// # Errors
    ///
    /// 当审计目录或文件无法创建、序列化或写入时返回错误。
    pub fn append(&self, event: &AuditEvent) -> io::Result<()> {
        let _guard = self
            .lock
            .lock()
            .map_err(|_| io::Error::other("审计文件锁已损坏"))?;
        ensure_parent(&self.path)?;
        let mut event = event.clone();
        event.action = self.redactor.redact(&event.action);
        event.result = self.redactor.redact(&event.result);
        let line = serde_json::to_string(&event).map_err(io::Error::other)?;
        let mut file = open_private_append(&self.path)?;
        file.write_all(line.as_bytes())?;
        file.write_all(b"\n")?;
        file.flush()
    }

    /// 将指定会话的审计事件导出为格式化 JSON 数组。
    ///
    /// # Errors
    ///
    /// 当源审计无法读取、目标文件无法创建或事件无法序列化时返回错误。
    pub fn export_session(
        &self,
        session_id: SessionId,
        destination: impl AsRef<Path>,
    ) -> io::Result<usize> {
        let _guard = self
            .lock
            .lock()
            .map_err(|_| io::Error::other("审计文件锁已损坏"))?;
        let destination = destination.as_ref();
        if paths_refer_to_same_target(&self.path, destination)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "审计导出目标不能覆盖源文件",
            ));
        }
        let events = self.read_session_unlocked(session_id)?;
        ensure_parent(destination)?;
        let bytes = serde_json::to_vec_pretty(&events).map_err(io::Error::other)?;
        let mut file = create_private_file(destination)?;
        file.write_all(&bytes)?;
        file.write_all(b"\n")?;
        file.flush()?;
        Ok(events.len())
    }

    fn read_session_unlocked(&self, session_id: SessionId) -> io::Result<Vec<AuditEvent>> {
        reject_symlink(&self.path)?;
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let file = open_private_read(&self.path)?;
        let reader = BufReader::new(file);
        let mut events = Vec::new();
        for (index, line) in reader.lines().enumerate() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let event = serde_json::from_str::<AuditEvent>(&line).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("审计文件第 {} 行无效：{error}", index + 1),
                )
            })?;
            if event.session_id == session_id {
                events.push(event);
            }
        }
        Ok(events)
    }
}

fn ensure_parent(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        reject_symlink(parent)?;
        std::fs::create_dir_all(parent)?;
        reject_symlink(parent)?;
        set_private_directory_permissions(parent)?;
    }
    Ok(())
}

fn reject_symlink(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || is_windows_reparse_point(&metadata) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "审计路径不允许使用符号链接或重解析点",
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
fn is_windows_reparse_point(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt as _;

    metadata.file_attributes() & 0x400 != 0
}

#[cfg(not(windows))]
fn is_windows_reparse_point(_metadata: &std::fs::Metadata) -> bool {
    false
}

fn normalized_compare_path(path: &Path) -> io::Result<PathBuf> {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return Ok(canonical);
    }
    let absolute = std::path::absolute(path)?;
    if let (Some(parent), Some(name)) = (absolute.parent(), absolute.file_name())
        && let Ok(canonical_parent) = std::fs::canonicalize(parent)
    {
        return Ok(canonical_parent.join(name));
    }
    Ok(absolute)
}

#[cfg(windows)]
fn compare_normalized_paths(left: &Path, right: &Path) -> bool {
    fn fold_windows_path(path: &Path) -> String {
        let raw = path.to_string_lossy();
        let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        stripped.replace('/', r"\").to_lowercase()
    }
    fold_windows_path(left) == fold_windows_path(right)
}

#[cfg(not(windows))]
fn compare_normalized_paths(left: &Path, right: &Path) -> bool {
    left == right
}

fn paths_refer_to_same_target(source: &Path, destination: &Path) -> io::Result<bool> {
    if destination == source {
        return Ok(true);
    }
    reject_symlink(destination)?;
    let normalized_source = normalized_compare_path(source)?;
    let normalized_destination = normalized_compare_path(destination)?;
    Ok(compare_normalized_paths(
        &normalized_source,
        &normalized_destination,
    ))
}

fn ensure_regular_file(file: &File) -> io::Result<()> {
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "审计路径必须是普通文件",
        ));
    }
    Ok(())
}

fn open_private_read(path: &Path) -> io::Result<File> {
    reject_symlink(path)?;
    let mut options = OpenOptions::new();
    options.read(true);
    apply_unix_no_follow(&mut options);
    let file = options.open(path)?;
    ensure_regular_file(&file)?;
    Ok(file)
}

fn open_private_append(path: &Path) -> io::Result<File> {
    reject_symlink(path)?;
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    set_private_create_mode(&mut options);
    let file = options.open(path)?;
    ensure_regular_file(&file)?;
    set_private_file_permissions(&file)?;
    Ok(file)
}

fn create_private_file(path: &Path) -> io::Result<File> {
    reject_symlink(path)?;
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    set_private_create_mode(&mut options);
    let file = options.open(path)?;
    ensure_regular_file(&file)?;
    set_private_file_permissions(&file)?;
    Ok(file)
}

#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "riscv32",
        target_arch = "riscv64",
        target_arch = "loongarch64"
    )
))]
const UNIX_O_NOFOLLOW: i32 = 0o400_000;

#[cfg(all(target_os = "linux", any(target_arch = "arm", target_arch = "aarch64")))]
const UNIX_O_NOFOLLOW: i32 = 0o100_000;

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
const UNIX_O_NOFOLLOW: i32 = 0x0100;

#[cfg(all(
    unix,
    not(any(
        all(
            target_os = "linux",
            any(
                target_arch = "x86",
                target_arch = "x86_64",
                target_arch = "riscv32",
                target_arch = "riscv64",
                target_arch = "loongarch64",
                target_arch = "arm",
                target_arch = "aarch64"
            )
        ),
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))
))]
const UNIX_O_NOFOLLOW: i32 = 0;

#[cfg(unix)]
fn apply_unix_no_follow(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;

    options.custom_flags(UNIX_O_NOFOLLOW);
}

#[cfg(not(unix))]
fn apply_unix_no_follow(_options: &mut OpenOptions) {}

#[cfg(unix)]
fn set_private_create_mode(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;

    options.mode(0o600);
    apply_unix_no_follow(options);
}

#[cfg(not(unix))]
fn set_private_create_mode(_options: &mut OpenOptions) {}

#[cfg(unix)]
fn set_private_directory_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps)]
fn set_private_directory_permissions(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_private_file_permissions(file: &File) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    file.set_permissions(std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps)]
fn set_private_file_permissions(_file: &File) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use remoteops_domain::{
        ApprovalState, ControllerInstanceId, ControllerOwnerId, EventSource, PermissionMode,
        RequestId,
    };

    use super::*;

    #[test]
    fn redacts_common_secret_forms() {
        let redactor = Redactor::default();
        let input = "password=hunter2 Authorization: Bearer abc.def api_key:sk-example123456 --password 'quoted secret' https://user:url-secret@example.test AccountKey=storage-secret eyJaaaaaaaaaaa.bbbbbbbbbbb.ccccccccccc -----BEGIN PRIVATE KEY-----\nprivate-material\n-----END PRIVATE KEY-----";
        let output = redactor.redact(input);

        assert!(!output.contains("hunter2"));
        assert!(!output.contains("abc.def"));
        assert!(!output.contains("sk-example123456"));
        assert!(!output.contains("quoted secret"));
        assert!(!output.contains("url-secret"));
        assert!(!output.contains("storage-secret"));
        assert!(!output.contains("eyJaaaaaaaaaaa"));
        assert!(!output.contains("private-material"));
        assert!(output.contains("[REDACTED]"));
    }

    #[test]
    fn redacts_plink_password_and_quoted_assignments_without_hiding_pwfile() {
        let redactor = Redactor::default();
        for input in [
            "plink.exe -pw 'synthetic secret tail' host command",
            "plink.exe -pw=\"synthetic secret tail\" host command",
            "tool --password='synthetic secret tail'",
            "password=\"synthetic secret tail\"; ordinary output",
            "tool --passphrase 'synthetic secret tail'",
        ] {
            let output = redactor.redact(input);
            assert!(!output.contains("synthetic"));
            assert!(!output.contains("secret tail"));
            assert!(output.contains("[REDACTED]"));
        }
        let file_argument = "plink.exe -pwfile C:/temporary/credential.pw host command";
        assert_eq!(redactor.redact(file_argument), file_argument);
    }

    #[test]
    fn redacts_json_secrets_kv_secrets_standalone_bearer_redis_uri_and_truncated_keys() {
        let redactor = Redactor::default();
        let json_payload = r#"{"password": "json-pw-1", "api_key": "json-ak-2", "token": "json-tk-3", "secret": "json-sec-4", "client_secret": "json-cs-5", "app_secret": "json-as-6", "passwd": "json-pd-7", "pwd": "json-pwd-8", "session_id": "keep-session-id"}"#;
        let redacted_json = redactor.redact(json_payload);
        for leaked in [
            "json-pw-1",
            "json-ak-2",
            "json-tk-3",
            "json-sec-4",
            "json-cs-5",
            "json-as-6",
            "json-pd-7",
            "json-pwd-8",
        ] {
            assert!(!redacted_json.contains(leaked), "JSON 值未脱敏：{leaked}");
        }
        assert!(redacted_json.contains("keep-session-id"));

        let kv_payload = "secret=kv-sec-1 CLIENT_SECRET=kv-cs-2 app_secret='kv as 3' PWD=kv-pwd-4 Bearer standalone-bearer-5";
        let redacted_kv = redactor.redact(kv_payload);
        for leaked in [
            "kv-sec-1",
            "kv-cs-2",
            "kv as 3",
            "kv-pwd-4",
            "standalone-bearer-5",
        ] {
            assert!(
                !redacted_kv.contains(leaked),
                "键值或 Bearer 未脱敏：{leaked}"
            );
        }
        assert!(redacted_kv.contains("Bearer [REDACTED]"));

        let uri_payload = "redis://:redis-pass-only@192.0.2.10:6379/0 postgres://admin:pg-pass@192.0.2.11:5432/db http://192.0.2.12:8080/users/alice@example.test";
        let redacted_uri = redactor.redact(uri_payload);
        assert!(!redacted_uri.contains("redis-pass-only"));
        assert!(!redacted_uri.contains("pg-pass"));
        assert!(redacted_uri.contains("redis://:[REDACTED]@192.0.2.10:6379/0"));
        assert!(redacted_uri.contains("postgres://admin:[REDACTED]@192.0.2.11:5432/db"));
        assert!(redacted_uri.contains("http://192.0.2.12:8080/users/alice@example.test"));

        let truncated_to_eof = concat!(
            "prefix -----BEGIN ",
            "RSA PRIVATE KEY-----\nfake-key-line-1\nfake-key-line-2"
        );
        let redacted_eof = redactor.redact(truncated_to_eof);
        assert!(!redacted_eof.contains("fake-key-line-1"));
        assert!(!redacted_eof.contains("fake-key-line-2"));
        assert!(redacted_eof.contains("[REDACTED PRIVATE KEY]"));

        let truncated_before_paragraph = concat!(
            "before\n-----BEGIN ",
            "PRIVATE KEY-----\npart1secret\npart2secret\n\nafter-safe-paragraph"
        );
        let redacted_para = redactor.redact(truncated_before_paragraph);
        assert!(!redacted_para.contains("part1secret"));
        assert!(!redacted_para.contains("part2secret"));
        assert!(redacted_para.contains("[REDACTED PRIVATE KEY]"));
        assert!(redacted_para.contains("after-safe-paragraph"));
    }

    #[test]
    fn hashes_known_value() {
        assert_eq!(
            sha256_bytes(b"remoteops"),
            "2824337d3ca6fe3a9498bf56e1117c3f360eaacc3288eb8647c7bb035b4e7e48"
        );
    }

    #[test]
    fn persists_redacted_events_and_exports_one_session() {
        let test_root = std::env::temp_dir().join(format!(
            "remoteops-audit-{}",
            remoteops_domain::SessionId::new()
        ));
        let log_path = test_root.join("audit.jsonl");
        let export_path = test_root.join("export.json");
        let store = JsonlAuditStore::new(&log_path);
        let first_session = SessionId::new();
        let second_session = SessionId::new();
        for session_id in [first_session, second_session] {
            store
                .append(&AuditEvent {
                    session_id,
                    request_id: Some(RequestId::new()),
                    owner_id: Some(ControllerOwnerId::new()),
                    controller_instance_id: Some(ControllerInstanceId::new()),
                    source: EventSource::Ai,
                    action: "run_command password=secret".to_owned(),
                    result: "token=example".to_owned(),
                    approval: ApprovalState::NotRequired,
                    permission_mode: PermissionMode::FullAccess,
                    occurred_at: Utc::now(),
                })
                .expect("审计事件应写入");
        }

        let count = store
            .export_session(first_session, &export_path)
            .expect("应导出指定会话");
        let source = std::fs::read_to_string(&log_path).expect("应读取审计源文件");
        let export = std::fs::read_to_string(&export_path).expect("应读取导出文件");

        assert_eq!(count, 1);
        assert!(!source.contains("secret"));
        assert!(!source.contains("example"));
        assert!(export.contains(&first_session.to_string()));
        assert!(!export.contains(&second_session.to_string()));
        let _ = std::fs::remove_dir_all(test_root);
    }

    #[test]
    fn reads_legacy_events_without_owner_fields() {
        let session_id = SessionId::new();
        let json = format!(
            r#"{{"session_id":"{session_id}","request_id":null,"source":"system","action":"legacy","result":"ok","approval":"not_required","occurred_at":"2026-08-06T00:00:00Z"}}"#
        );

        let event: AuditEvent = serde_json::from_str(&json).expect("旧审计记录应保持可读取");

        assert_eq!(event.owner_id, None);
        assert_eq!(event.controller_instance_id, None);
        assert_eq!(event.permission_mode, PermissionMode::ApprovalRequired);
    }

    #[test]
    fn redacts_remoteops_tokens_and_rejects_dot_alias_self_export() {
        let redactor = Redactor::default();
        let text = "roc1.00000000-0000-0000-0000-000000000001.secretvalue123 roh1.00000000-0000-0000-0000-000000000002.humansecret123 remoteops-setup-v1.eyJzdWJqb2luIjoxfQ";
        let redacted = redactor.redact(text);
        assert!(!redacted.contains("secretvalue123"));
        assert!(!redacted.contains("humansecret123"));
        assert!(!redacted.contains("eyJzdWJqb2luIjoxfQ"));
        assert!(redacted.contains("[REDACTED REMOTEOPS TOKEN]"));

        let test_root = std::env::temp_dir().join(format!(
            "remoteops-audit-self-{}",
            remoteops_domain::SessionId::new()
        ));
        let log_path = test_root.join("audit.jsonl");
        let store = JsonlAuditStore::new(&log_path);
        let session_id = SessionId::new();
        store
            .append(&AuditEvent {
                session_id,
                request_id: None,
                owner_id: None,
                controller_instance_id: None,
                source: EventSource::Ai,
                action: "check".into(),
                result: "ok".into(),
                approval: ApprovalState::NotRequired,
                permission_mode: PermissionMode::ReadOnly,
                occurred_at: Utc::now(),
            })
            .unwrap();
        let alias = test_root.join(".").join("audit.jsonl");
        assert!(store.export_session(session_id, alias).is_err());
        let _ = std::fs::remove_dir_all(test_root);
    }

    #[cfg(windows)]
    #[test]
    fn rejects_case_insensitive_same_target_for_missing_files_on_windows() {
        let test_root = std::env::temp_dir().join(format!(
            "remoteops-audit-case-{}",
            remoteops_domain::SessionId::new()
        ));
        let source = test_root.join("audit.jsonl");
        let upper = test_root.join("AUDIT.JSONL");
        let other = test_root.join("export.json");

        assert!(paths_refer_to_same_target(&source, &upper).expect("路径比较应成功"));
        assert!(!paths_refer_to_same_target(&source, &other).expect("不同文件应区分"));

        let store = JsonlAuditStore::new(&source);
        assert!(store.export_session(SessionId::new(), &upper).is_err());

        std::fs::create_dir_all(&test_root).expect("应创建临时目录");
        reject_symlink(&test_root).expect("普通目录不应被误判为重解析点");
        let _ = std::fs::remove_dir_all(test_root);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_file_and_parent_directory_on_unix() {
        use std::os::unix::fs::symlink;

        let test_root = std::env::temp_dir().join(format!(
            "remoteops-audit-symlink-{}",
            remoteops_domain::SessionId::new()
        ));
        std::fs::create_dir_all(&test_root).expect("应创建临时目录");
        let real_file = test_root.join("real.jsonl");
        std::fs::write(&real_file, "").expect("应创建真实文件");
        let link_file = test_root.join("link.jsonl");
        symlink(&real_file, &link_file).expect("应创建文件符号链接");

        let link_store = JsonlAuditStore::new(&link_file);
        assert!(
            link_store
                .export_session(SessionId::new(), test_root.join("out.json"))
                .is_err()
        );
        assert!(
            link_store
                .append(&AuditEvent {
                    session_id: SessionId::new(),
                    request_id: None,
                    owner_id: None,
                    controller_instance_id: None,
                    source: EventSource::Ai,
                    action: "check".into(),
                    result: "ok".into(),
                    approval: ApprovalState::NotRequired,
                    permission_mode: PermissionMode::ReadOnly,
                    occurred_at: Utc::now(),
                })
                .is_err()
        );

        let real_dir = test_root.join("real_dir");
        std::fs::create_dir_all(&real_dir).expect("应创建真实目录");
        let link_dir = test_root.join("link_dir");
        symlink(&real_dir, &link_dir).expect("应创建目录符号链接");
        assert!(ensure_parent(&link_dir.join("audit.jsonl")).is_err());
        let _ = std::fs::remove_dir_all(test_root);
    }
}
