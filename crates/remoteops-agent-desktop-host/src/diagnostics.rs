//! Win32 桌面宿主本地脱敏运行诊断日志（含 `visual_probe` 与生命周期事件，严禁落盘凭据或控制码）。

use chrono::Utc;
use remoteops_product::ProductProfile;
use std::{
    fs::{self, OpenOptions},
    io::Write as _,
    path::{Path, PathBuf},
};

const MAX_DIAGNOSTIC_LOG_BYTES: u64 = 512 * 1024;
const MAX_RETAINED_LOG_FILES: usize = 10;
const LOG_PREFIX: &str = "agent-native-runtime-";

/// 有界且强制脱敏的本地运行诊断日志写入器。
pub(super) struct RuntimeDiagnostics {
    path: Option<PathBuf>,
    written_bytes: u64,
    capped: bool,
}

impl RuntimeDiagnostics {
    /// 按产品配置在标准诊断目录中初始化本次进程的运行日志文件。
    pub(super) fn start(profile: &ProductProfile, explicit_config: Option<&Path>) -> Self {
        let directories = diagnostic_directories(profile, explicit_config);
        Self::start_in_directories(&directories, &profile.id, &profile.version)
    }

    fn start_in_directories(directories: &[PathBuf], product_id: &str, version: &str) -> Self {
        let timestamp = Utc::now().format("%Y%m%d-%H%M%S");
        let file_name = format!("{LOG_PREFIX}{timestamp}-{}.log", std::process::id());
        let header = remoteops_agent::redact_diagnostic(&format!(
            "{product_id} runtime diagnostics\nproduct_version: {version}\nhost_version: {}\ntime_utc: {}\nprocess_id: {}\nstage: process_started\n",
            env!("CARGO_PKG_VERSION"),
            Utc::now().to_rfc3339(),
            std::process::id()
        ));
        for directory in directories {
            if fs::create_dir_all(directory).is_ok() {
                prune_old_logs(directory);
                let path = directory.join(&file_name);
                if fs::write(&path, &header).is_ok() {
                    return Self {
                        path: Some(path),
                        written_bytes: header.len() as u64,
                        capped: false,
                    };
                }
            }
        }
        Self {
            path: None,
            written_bytes: 0,
            capped: false,
        }
    }

    /// 返回当前日志文件路径（仅用于诊断和测试核验）。
    #[cfg(test)]
    pub(super) fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// 记录不包含凭据或控制码的生命周期阶段。
    pub(super) fn record_stage(&mut self, stage: &str) {
        self.append_raw(&format!(
            "time_utc: {}\nstage: {}\n",
            Utc::now().to_rfc3339(),
            sanitize_line(stage)
        ));
    }

    /// 记录经过强制脱敏的单行诊断键值（如 `visual_probe`、错误摘要或连接状态）。
    pub(super) fn record_detail(&mut self, key: &str, value: impl std::fmt::Display) {
        let raw = value.to_string();
        let formatted = if key == "visual_probe" {
            summarize_visual_probe_detail(&raw)
        } else {
            raw
        };
        let sanitized = sanitize_line(&formatted);
        self.append_raw(&format!(
            "{}: {} ({})\n",
            sanitize_line(key),
            sanitized,
            Utc::now().to_rfc3339()
        ));
    }

    fn append_raw(&mut self, content: &str) {
        if self.capped {
            return;
        }
        let Some(path) = &self.path else {
            return;
        };
        let bytes = content.as_bytes();
        if self.written_bytes.saturating_add(bytes.len() as u64) > MAX_DIAGNOSTIC_LOG_BYTES {
            self.capped = true;
            if let Ok(mut file) = OpenOptions::new().append(true).open(path) {
                let _ = writeln!(
                    file,
                    "stage: diagnostic_log_capped (limit_bytes={MAX_DIAGNOSTIC_LOG_BYTES})"
                );
            }
            return;
        }
        let Ok(mut file) = OpenOptions::new().append(true).open(path) else {
            return;
        };
        if file.write_all(bytes).is_ok() {
            self.written_bytes = self.written_bytes.saturating_add(bytes.len() as u64);
        }
    }
}

/// 从 `OperationLog` 文本中识别中英文图形探测摘要，供持久化诊断日志提取。
pub(super) fn extract_visual_probe_diagnostic(message: &str) -> Option<&str> {
    message
        .strip_prefix("图形探测：")
        .or_else(|| message.strip_prefix("Visual probe: "))
}

/// 从 `visual_probe` 原文中优先提取 `visual` 能力状态与耗时摘要，避免被 512 字符上限在长 JSON 中段截断。
fn summarize_visual_probe_detail(raw: &str) -> String {
    let Some(json_start) = raw.find('{') else {
        return raw.to_owned();
    };
    let prefix = raw[..json_start].trim();
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw[json_start..]) else {
        return raw.to_owned();
    };
    let Some(caps) = parsed
        .get("capabilities")
        .and_then(serde_json::Value::as_array)
    else {
        return raw.to_owned();
    };
    let visual = caps
        .iter()
        .find(|item| item.get("capability").and_then(serde_json::Value::as_str) == Some("visual"));
    let Some(visual) = visual else {
        return raw.to_owned();
    };
    let status = visual
        .get("status")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    let reasons: Vec<&str> = visual
        .get("reasons")
        .and_then(serde_json::Value::as_array)
        .map(|items| items.iter().filter_map(serde_json::Value::as_str).collect())
        .unwrap_or_default();
    if reasons.is_empty() {
        format!("{prefix} visual={status} capabilities_count={}", caps.len())
    } else {
        format!(
            "{prefix} visual={status} reasons=[{}] capabilities_count={}",
            reasons.join(","),
            caps.len()
        )
    }
}

fn sanitize_line(input: &str) -> String {
    remoteops_agent::redact_diagnostic(input)
        .replace(['\r', '\n'], " ")
        .chars()
        .take(512)
        .collect()
}

fn diagnostic_directories(
    profile: &ProductProfile,
    explicit_config: Option<&Path>,
) -> Vec<PathBuf> {
    // 显式指定配置文件（如测试/隔离运行）时，日志落在同目录 `logs`，不污染日常用户目录。
    if let Some(config) = explicit_config {
        let mut dirs = Vec::new();
        if let Some(parent) = config.parent().filter(|p| !p.as_os_str().is_empty()) {
            dirs.push(parent.join("logs"));
        }
        dirs.push(
            std::env::temp_dir()
                .join(&profile.directory_name)
                .join("logs"),
        );
        return dirs;
    }
    vec![
        profile.paths().diagnostics,
        std::env::temp_dir()
            .join(&profile.directory_name)
            .join("logs"),
    ]
}

fn prune_old_logs(directory: &Path) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut files: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(LOG_PREFIX)
                && Path::new(&name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("log"))
            {
                Some((name, entry.path()))
            } else {
                None
            }
        })
        .collect();
    if files.len() < MAX_RETAINED_LOG_FILES {
        return;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let remove_count = files.len().saturating_sub(MAX_RETAINED_LOG_FILES - 1);
    for (_, path) in files.into_iter().take(remove_count) {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_persists_visual_probe_and_redacts_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let mut diag = RuntimeDiagnostics::start_in_directories(
            &[dir.path().to_path_buf()],
            "jlai-test",
            "0.4.0-jlai.50",
        );
        let path = diag.path().expect("日志文件应已创建").to_path_buf();
        let zh = extract_visual_probe_diagnostic(
            "图形探测：visual_probe_ready; elapsed_ms=32; Authorization: Bearer secret-token-123",
        )
        .expect("应识别中文图形探测");
        diag.record_detail("visual_probe", zh);
        let en = extract_visual_probe_diagnostic(
            "Visual probe: visual_probe_error; elapsed_ms=41; token=top-secret-456",
        )
        .expect("应识别英文图形探测");
        diag.record_detail("visual_probe", en);
        let verbose_json = format!(
            "visual_probe_ready; elapsed_ms=1; {{\"capabilities\":[{}, {{\"capability\":\"visual\",\"status\":\"available\",\"reasons\":[]}}]}}",
            (0..10)
                .map(|i| format!(
                    "{{\"capability\":\"cap_{i}\",\"status\":\"available\",\"reasons\":[]}}"
                ))
                .collect::<Vec<_>>()
                .join(",")
        );
        diag.record_detail("visual_probe", &verbose_json);
        diag.record_stage("agent_connected");

        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("jlai-test runtime diagnostics"));
        assert!(content.contains("product_version: 0.4.0-jlai.50"));
        assert!(content.contains("visual_probe: visual_probe_ready; elapsed_ms=32;"));
        assert!(content.contains("visual_probe: visual_probe_error; elapsed_ms=41;"));
        assert!(content.contains(
            "visual_probe: visual_probe_ready; elapsed_ms=1; visual=available capabilities_count=11"
        ));
        assert!(content.contains("stage: agent_connected"));
        assert!(!content.contains("secret-token-123"));
        assert!(!content.contains("top-secret-456"));
    }

    #[test]
    fn diagnostics_enforces_size_cap_and_prunes_old_files() {
        let dir = tempfile::tempdir().unwrap();
        for idx in 0..12 {
            let name = format!("{LOG_PREFIX}20260101-0000{idx:02}-1.log");
            fs::write(dir.path().join(name), "old").unwrap();
        }
        let mut diag = RuntimeDiagnostics::start_in_directories(
            &[dir.path().to_path_buf()],
            "jlai-test",
            "0.4.0-jlai.50",
        );
        let retained = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .count();
        assert!(retained <= MAX_RETAINED_LOG_FILES);

        let payload = "x".repeat(480);
        for _ in 0..1_300 {
            diag.record_detail("burst", &payload);
        }
        let path = diag.path().unwrap();
        let meta = fs::metadata(path).unwrap();
        assert!(meta.len() <= MAX_DIAGNOSTIC_LOG_BYTES + 256);
        let text = fs::read_to_string(path).unwrap();
        assert!(text.contains("diagnostic_log_capped"));
    }
}
