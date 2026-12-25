//! `RemoteOps` 共享国际化资源加载器。

use std::{collections::BTreeMap, env, fmt, fs, path::Path, str::FromStr};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 支持的界面语言。
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub enum Language {
    /// 简体中文。
    #[default]
    ZhCn,
    /// 美国英语。
    EnUs,
}

impl Language {
    /// 从 BCP-47 或常见系统语言字符串解析语言。
    #[must_use]
    pub fn parse(value: &str) -> Self {
        let value = value.trim().to_ascii_lowercase();
        if value.starts_with("en") {
            Self::EnUs
        } else {
            Self::ZhCn
        }
    }

    /// 按环境变量和操作系统区域设置推断首选语言。
    #[must_use]
    pub fn detect() -> Self {
        env::var("REMOTEOPS_LANG")
            .or_else(|_| env::var("LANGUAGE"))
            .or_else(|_| env::var("LANG"))
            .ok()
            .or_else(sys_locale::get_locale)
            .map_or(Self::ZhCn, |value| Self::parse(&value))
    }

    /// Detect system language without consulting another product's environment prefix.
    #[must_use]
    pub fn detect_system() -> Self {
        env::var("LANGUAGE")
            .or_else(|_| env::var("LANG"))
            .ok()
            .or_else(sys_locale::get_locale)
            .map_or(Self::ZhCn, |value| Self::parse(&value))
    }

    /// 返回稳定语言标识。
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN",
            Self::EnUs => "en-US",
        }
    }
}

impl fmt::Display for Language {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.code())
    }
}

impl FromStr for Language {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let normalized = value.trim().to_ascii_lowercase();
        if normalized.starts_with("zh") {
            Ok(Self::ZhCn)
        } else if normalized.starts_with("en") {
            Ok(Self::EnUs)
        } else {
            Err(format!(
                "Unsupported language: {value}. Supported values: zh-CN, en-US"
            ))
        }
    }
}

/// 语言包加载错误。
#[derive(Debug, Error)]
pub enum I18nError {
    /// 文件读取失败。
    #[error("failed to read language pack: {0}")]
    Io(#[from] std::io::Error),
    /// JSON 格式无效。
    #[error("invalid language pack JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// 语言包包含空键或空值。
    #[error("language pack contains an empty key or value")]
    InvalidEntry,
}

/// 只包含文本和占位符的安全语言包。
#[derive(Clone, Debug)]
pub struct Translator {
    language: Language,
    fallback: Language,
    entries: BTreeMap<String, String>,
    fallback_entries: BTreeMap<String, String>,
}

impl Translator {
    /// 按系统环境创建内置翻译器。
    #[must_use]
    pub fn detect() -> Self {
        Self::new(Language::detect())
    }

    /// 创建指定语言的内置翻译器。
    #[must_use]
    pub fn new(language: Language) -> Self {
        let entries = builtin_entries(language);
        let fallback_entries = builtin_entries(Language::ZhCn);
        Self {
            language,
            fallback: Language::ZhCn,
            entries,
            fallback_entries,
        }
    }

    /// 切换当前语言并重新加载内置文案。
    pub fn set_language(&mut self, language: Language) {
        self.language = language;
        self.entries = builtin_entries(language);
    }

    /// 返回当前语言。
    #[must_use]
    pub const fn language(&self) -> Language {
        self.language
    }

    /// 从外部 JSON 语言包覆盖当前语言；失败时由调用方保留旧翻译器。
    ///
    /// # Errors
    ///
    /// 当文件无法读取、JSON 无效或包含空键值时返回错误。
    pub fn overlay_file(&mut self, path: impl AsRef<Path>) -> Result<(), I18nError> {
        let text = fs::read_to_string(path)?;
        let entries: BTreeMap<String, String> = serde_json::from_str(&text)?;
        self.overlay_entries(entries)
    }

    /// Overlay product-owned localized text.
    /// # Errors
    /// Empty keys or values are rejected.
    pub fn overlay_entries(&mut self, entries: BTreeMap<String, String>) -> Result<(), I18nError> {
        for (key, value) in &entries {
            if key.trim().is_empty() || value.trim().is_empty() {
                return Err(I18nError::InvalidEntry);
            }
        }
        self.entries.extend(entries);
        Ok(())
    }

    /// 获取文案；当前语言缺失时回退到中文，再缺失时返回键名。
    #[must_use]
    pub fn text(&self, key: &str) -> String {
        self.entries
            .get(key)
            .or_else(|| self.fallback_entries.get(key))
            .cloned()
            .unwrap_or_else(|| key.to_owned())
    }

    /// 获取文案并替换简单的 `{name}` 占位符。
    #[must_use]
    pub fn text_with(&self, key: &str, replacements: &[(&str, &str)]) -> String {
        let mut value = self.text(key);
        for (name, replacement) in replacements {
            value = value.replace(&format!("{{{name}}}"), replacement);
        }
        value
    }

    /// 返回回退语言。
    #[must_use]
    pub const fn fallback_language(&self) -> Language {
        self.fallback
    }
}

#[derive(Deserialize)]
struct EmbeddedLanguageFile(BTreeMap<String, String>);

fn builtin_entries(language: Language) -> BTreeMap<String, String> {
    let text = match language {
        Language::ZhCn => include_str!("../resources/zh-CN.json"),
        Language::EnUs => include_str!("../resources/en-US.json"),
    };
    serde_json::from_str::<EmbeddedLanguageFile>(text)
        .map(|file| file.0)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_and_falls_back_safely() {
        assert_eq!(Language::parse("en-US"), Language::EnUs);
        assert_eq!(Language::parse("zh-CN"), Language::ZhCn);
        let translator = Translator::new(Language::EnUs);
        assert_eq!(
            translator.text("app.agent_title"),
            "RemoteOps Remote Assistance"
        );
        assert_eq!(translator.text("missing.key"), "missing.key");
    }

    #[test]
    fn embedded_languages_expose_the_same_keys() {
        let zh = builtin_entries(Language::ZhCn);
        let en = builtin_entries(Language::EnUs);
        assert_eq!(
            zh.keys().collect::<Vec<_>>(),
            en.keys().collect::<Vec<_>>(),
            "内置中英文语言包必须保持相同键集合"
        );
        for (lang, entries) in [(Language::ZhCn, &zh), (Language::EnUs, &en)] {
            for (key, value) in entries {
                assert!(
                    !key.trim().is_empty() && !value.trim().is_empty(),
                    "{lang} 语言包存在空键或空值: {key:?}"
                );
            }
        }
    }

    #[test]
    fn language_parsing_and_errors_are_clear_english() {
        let err = "fr-FR".parse::<Language>().unwrap_err();
        assert!(err.contains("Unsupported language: fr-FR"));
        assert!(err.contains("zh-CN"));
        assert!(err.contains("en-US"));
        assert_eq!(
            I18nError::InvalidEntry.to_string(),
            "language pack contains an empty key or value"
        );
    }

    #[test]
    fn replaces_only_text_placeholders() {
        let translator = Translator::new(Language::ZhCn);
        assert_eq!(
            translator.text_with("controller.session_id", &[("id", "session-1")]),
            "会话 ID：session-1"
        );
    }

    #[test]
    fn gui_sources_reference_only_existing_i18n_keys() {
        let zh = builtin_entries(Language::ZhCn);
        let en = builtin_entries(Language::EnUs);
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("crate should live under crates/");
        let mut checked_files = 0usize;
        let mut checked_keys = 0usize;
        let mut missing = Vec::new();
        for relative in [
            "apps/remoteops-agent-gui/src",
            "apps/remoteops-controller-gui/src",
        ] {
            let root = workspace_root.join(relative);
            let mut files = Vec::new();
            collect_rs_files(&root, &mut files);
            for file in files {
                checked_files += 1;
                let source = fs::read_to_string(&file).expect("GUI source file should be readable");
                // 只扫描正式代码，跳过文末单元测试模块里的占位测试字符串。
                let prod = source
                    .split_once("\nmod tests {")
                    .map_or(source.as_str(), |(before, _)| before);
                for (line, key) in extract_i18n_keys(prod) {
                    checked_keys += 1;
                    if !zh.contains_key(&key) || !en.contains_key(&key) {
                        missing.push(format!("{}:{line}: {key}", file.display()));
                    }
                }
            }
        }
        assert!(checked_files > 0, "expected to scan GUI Rust source files");
        assert!(checked_keys > 50, "expected to find GUI i18n keys");
        assert!(
            missing.is_empty(),
            "Found missing i18n keys referenced by GUI sources:\n{}",
            missing.join("\n")
        );
    }

    fn collect_rs_files(dir: &Path, output: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_rs_files(&path, output);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                output.push(path);
            }
        }
    }

    fn is_non_key_file_name(literal: &str) -> bool {
        Path::new(literal).extension().is_some_and(|ext| {
            ["json", "ron", "exe", "log", "toml"]
                .iter()
                .any(|suffix| ext.eq_ignore_ascii_case(suffix))
        })
    }

    fn skip_raw_string(bytes: &[u8], start: usize, line: &mut usize) -> Option<usize> {
        let mut hashes = 0usize;
        let mut probe = start + 1;
        while bytes.get(probe) == Some(&b'#') {
            hashes += 1;
            probe += 1;
        }
        if bytes.get(probe) != Some(&b'"') {
            return None;
        }
        let mut index = probe + 1;
        while index < bytes.len() {
            if bytes[index] == b'\n' {
                *line += 1;
            }
            if bytes[index] == b'"'
                && bytes
                    .get(index + 1..index + 1 + hashes)
                    .is_some_and(|slice| slice.iter().all(|ch| *ch == b'#'))
            {
                return Some(index + 1 + hashes);
            }
            index += 1;
        }
        Some(bytes.len())
    }

    fn is_i18n_key_literal(literal: &str, from_translator_call: bool) -> bool {
        const KEY_PREFIXES: [&str; 7] = [
            "agent.",
            "controller.",
            "serial.",
            "status.",
            "control.",
            "app.",
            "language.",
        ];
        let is_key_chars = !literal.is_empty()
            && literal.bytes().all(|ch| {
                ch.is_ascii_lowercase()
                    || ch.is_ascii_uppercase()
                    || ch.is_ascii_digit()
                    || matches!(ch, b'.' | b'_' | b'-')
            });
        let has_known_prefix = KEY_PREFIXES
            .iter()
            .any(|prefix| literal.starts_with(prefix));
        is_key_chars
            && ((from_translator_call && literal.contains('.'))
                || (has_known_prefix && !is_non_key_file_name(literal)))
    }

    fn extract_i18n_keys(source: &str) -> Vec<(usize, String)> {
        const CALL_MARKERS: [&str; 4] = [".text(", ".text_with(", "self.t(", " t("];

        let mut results = Vec::new();
        let bytes = source.as_bytes();
        let mut index = 0usize;
        let mut line = 1usize;
        let mut in_line_comment = false;
        let mut in_block_comment = false;

        while index < bytes.len() {
            let byte = bytes[index];
            if byte == b'\n' {
                line += 1;
                in_line_comment = false;
                index += 1;
            } else if in_line_comment {
                index += 1;
            } else if in_block_comment {
                if byte == b'*' && bytes.get(index + 1) == Some(&b'/') {
                    in_block_comment = false;
                    index += 2;
                } else {
                    index += 1;
                }
            } else if byte == b'/' && bytes.get(index + 1) == Some(&b'/') {
                in_line_comment = true;
                index += 2;
            } else if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
                in_block_comment = true;
                index += 2;
            } else if byte == b'r'
                && let Some(next_index) = skip_raw_string(bytes, index, &mut line)
            {
                index = next_index;
            } else if byte == b'"' {
                let quote_line = line;
                let mut window_start = index.saturating_sub(32);
                while window_start < index && !source.is_char_boundary(window_start) {
                    window_start += 1;
                }
                let from_translator_call = CALL_MARKERS
                    .iter()
                    .any(|marker| source[window_start..index].trim_end().ends_with(marker));
                let start = index + 1;
                index += 1;
                let mut escaped = false;
                while index < bytes.len() {
                    let current = bytes[index];
                    if current == b'\n' {
                        line += 1;
                    }
                    if escaped {
                        escaped = false;
                    } else if current == b'\\' {
                        escaped = true;
                    } else if current == b'"' {
                        break;
                    }
                    index += 1;
                }
                let literal = &source[start..index];
                index = (index + 1).min(bytes.len());
                if is_i18n_key_literal(literal, from_translator_call) {
                    results.push((quote_line, literal.to_owned()));
                }
            } else {
                index += 1;
            }
        }
        results
    }
}
