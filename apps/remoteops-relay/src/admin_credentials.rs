fn obvious_secret(value: &str) -> bool {
    let trimmed = value.trim();
    let normalized = trimmed.to_ascii_lowercase();
    trimmed.is_empty()
        || trimmed.chars().all(char::is_numeric)
        || normalized.starts_with("replace-with-")
        || matches!(
            normalized
                .trim_end_matches(|ch: char| ch.is_ascii_digit() || ch.is_ascii_punctuation()),
            "password" | "changeme" | "admin" | "qwerty" | "letmein"
        )
        || (1..=4).any(|period| {
            trimmed.len() >= period * 2
                && trimmed.as_bytes()[period..]
                    .iter()
                    .zip(trimmed.bytes())
                    .all(|(later, earlier)| *later == earlier)
        })
}

pub(super) fn password(value: &str, other_credentials: &[&str]) -> Result<(), &'static str> {
    if value.len() > 1024
        || value.trim().chars().count() < 12
        || value.chars().any(char::is_control)
        || obvious_secret(value)
    {
        return Err("管理密码至少需要 12 个字符，且不能使用弱口令或示例值");
    }
    if other_credentials.contains(&value) {
        return Err("管理密码必须独立于其他认证凭据");
    }
    Ok(())
}

pub(super) fn settings(
    token: Option<&str>,
    configured_password: Option<&str>,
    human: &str,
    ai: &str,
) -> Result<(), &'static str> {
    let token = token.unwrap_or_default();
    if !token.is_empty()
        && (!(32..=1024).contains(&token.len())
            || !token.bytes().all(|byte| byte.is_ascii_graphic())
            || obvious_secret(token)
            || [human, ai].contains(&token))
    {
        return Err("管理 Token 须为独立的随机凭据，至少 32 字节，且不能使用弱值或示例值");
    }
    if let Some(value) = configured_password.filter(|value| !value.is_empty()) {
        password(value, &[human, ai, token])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn administration_rejects_placeholders_weak_values_and_reused_roles() {
        let human = "test-human-role-independent-32-bytes";
        let ai = "test-ai-role-independent-32-bytes";
        let bearer = "test-management-independent-32-bytes";
        for token in [
            "short",
            "                                ",
            "abababababababababababababababab",
            "replace-with-a-random-management-token-at-least-32-bytes",
            human,
            ai,
        ] {
            assert!(settings(Some(token), None, human, ai).is_err());
        }
        for value in [
            "short",
            "123456789012",
            "Password123!",
            "replace-with-a-long-random-password",
            bearer,
            human,
            ai,
        ] {
            assert!(settings(Some(bearer), Some(value), human, ai).is_err());
        }
        assert!(
            settings(
                Some(bearer),
                Some("a long independent passphrase"),
                human,
                ai
            )
            .is_ok()
        );
        assert!(settings(None, None, human, ai).is_ok());
    }
}
