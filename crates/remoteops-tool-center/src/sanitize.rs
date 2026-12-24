//! 工具中心遥测与反馈的严格脱敏和环境解析。
//! 所有自由文本入库前均须经本模块过滤凭据、令牌、签名 URL、会话标识和 SQL 片段。

use std::sync::LazyLock;

use regex::Regex;
use remoteops_audit::Redactor;
use sha2::{Digest as _, Sha256};

static AUDIT_REDACTOR: LazyLock<Redactor> = LazyLock::new(Redactor::default);
static URL_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b[a-z][a-z0-9+.-]*://[^\s"'<>]+"#).expect("URL 脱敏正则必须有效")
});
static UUID_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b")
        .expect("UUID 脱敏正则必须有效")
});
static DASHED_CODE_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b[0-9a-z]{3}-[0-9a-z]{3}-[0-9a-z]{3}\b").expect("短码正则必须有效")
});
static CONTEXT_CODE_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(控制码|配对码|邀请码|pairing[_ -]?code|access[_ -]?code)\s*[:=：]?\s*[0-9a-z-]{6,16}")
        .expect("控制码语境正则必须有效")
});
static SQL_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:SELECT\s+[^\n]{1,300}\s+FROM\b|INSERT\s+INTO\b|UPDATE\s+[A-Za-z0-9_.\[\]`\x22]+\s+SET\b|DELETE\s+FROM\b|MERGE\s+INTO\b|DROP\s+(?:TABLE|DATABASE)\b|ALTER\s+TABLE\b|TRUNCATE\s+TABLE\b)[^\n]*",
    )
    .expect("SQL 脱敏正则必须有效")
});
static CONN_SECRET_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(pwd|password|user\s+id|uid|secret|token|apikey|api_key|sig|signature|x-amz-signature|x-amz-credential)\s*=\s*[^;\s&]+")
        .expect("连接串凭据正则必须有效")
});
static OPAQUE_SECRET_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b[A-Za-z0-9_+/=-]{40,}\b").expect("高熵不透明凭据正则必须有效"));
static WINDOWS_BUILD_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:10|6)\.\d+\.(\d{4,6})(?:\.\d+)?\b").expect("Windows build 正则必须有效")
});

/// 校验工具 ID、版本或子操作名的安全字符边界。
#[must_use]
pub fn is_valid_token_id(value: &str) -> bool {
    crate::valid_id(value)
}

/// 对遥测和反馈中的自由文本执行多层脱敏、控制字符清洗与长度截断。
#[must_use]
pub fn sanitize_text(input: &str, max_chars: usize) -> String {
    if max_chars == 0 || input.trim().is_empty() {
        return String::new();
    }
    let cleaned: String = input
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect();
    let redacted = AUDIT_REDACTOR.redact(&cleaned);
    let redacted = URL_PATTERN.replace_all(&redacted, |captures: &regex::Captures<'_>| {
        strip_url_secrets(&captures[0])
    });
    let redacted = UUID_PATTERN.replace_all(&redacted, "[REDACTED_ID]");
    let redacted = CONTEXT_CODE_PATTERN.replace_all(&redacted, "$1=[REDACTED_CODE]");
    let redacted = DASHED_CODE_PATTERN.replace_all(&redacted, "[REDACTED_CODE]");
    let redacted = SQL_PATTERN.replace_all(&redacted, "[REDACTED_SQL]");
    let redacted = CONN_SECRET_PATTERN.replace_all(&redacted, "$1=[REDACTED]");
    let redacted = OPAQUE_SECRET_PATTERN.replace_all(&redacted, "[REDACTED]");
    truncate_chars(redacted.trim(), max_chars)
}

/// 从 Agent 环境画像中的 `os_version` 解析 Windows Build 编号。
#[must_use]
pub fn parse_windows_build(os_family: &str, os_version: Option<&str>) -> Option<u32> {
    if !os_family.eq_ignore_ascii_case("windows") {
        return None;
    }
    let version = os_version?;
    WINDOWS_BUILD_PATTERN
        .captures(version)
        .and_then(|caps| caps.get(1))
        .and_then(|m| m.as_str().parse::<u32>().ok())
}

/// 将反馈提交方标识压缩为不可逆的短标签，不保存原始安装 ID 或 IP。
#[must_use]
pub fn short_reporter_tag(prefix: &str, raw_identity: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(raw_identity.as_bytes()));
    let short = &digest[..8];
    format!("{prefix}:{short}")
}

fn strip_url_secrets(raw: &str) -> String {
    url::Url::parse(raw).map_or_else(
        |_| "[REDACTED_URL]".to_owned(),
        |mut parsed| {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            parsed.set_fragment(None);
            parsed.to_string()
        },
    )
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let kept: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_none() {
        return kept;
    }
    if max_chars <= 1 {
        return "…".to_owned();
    }
    let mut shortened: String = kept.chars().take(max_chars - 1).collect();
    shortened.push('…');
    shortened
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_redacts_secrets_urls_uuids_codes_and_sql() {
        let raw = "调用失败 session_id=123e4567-e89b-12d3-a456-426614174000 控制码: 738-291-604 \
            token=roc1.11111111-1111-1111-1111-111111111111.secretpayload123 \
            https://alice:topsecret@files.example.com/pkg.zip?X-Amz-Signature=deadbeef#frag \
            SELECT id, phone FROM customers WHERE id = 1";
        let sanitized = sanitize_text(raw, 500);
        assert!(!sanitized.contains("123e4567-e89b-12d3-a456-426614174000"));
        assert!(!sanitized.contains("738-291-604"));
        assert!(!sanitized.contains("secretpayload123"));
        assert!(!sanitized.contains("topsecret"));
        assert!(!sanitized.contains("deadbeef"));
        assert!(!sanitized.contains("customers"));
        assert!(sanitized.contains("[REDACTED_ID]"));
        assert!(sanitized.contains("[REDACTED_CODE]"));
        assert!(sanitized.contains("[REDACTED_SQL]"));
        assert!(sanitized.contains("https://files.example.com/pkg.zip"));
    }

    #[test]
    fn sanitize_truncates_utf8_safely() {
        let text = "中文错误说明".repeat(50);
        let out = sanitize_text(&text, 20);
        assert_eq!(out.chars().count(), 20);
        assert!(out.ends_with('…'));
    }

    #[test]
    fn parse_windows_build_handles_english_and_chinese_ver_output() {
        assert_eq!(
            parse_windows_build(
                "windows",
                Some("Microsoft Windows [Version 10.0.19045.4529]")
            ),
            Some(19045)
        );
        assert_eq!(
            parse_windows_build("windows", Some("Microsoft Windows [版本 10.0.22631.3880]")),
            Some(22631)
        );
        assert_eq!(
            parse_windows_build("linux", Some("Ubuntu 24.04 10.0.19045")),
            None
        );
    }
}
