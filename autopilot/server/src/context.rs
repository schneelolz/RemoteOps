//! 本地 Markdown 只读背景知识提供器（实现 `ContextProvider`）与背景注册表。

use std::{collections::HashMap, fs, path::Path, sync::Arc};

use async_trait::async_trait;
use remoteops_autopilot_core::{
    ContextBootstrap, ContextError, ContextProvider, ContextScope, ContextSourceDescriptor,
    ContextSourceId, PolicyRuleSet, ReadChunk, SearchHit, SearchPage,
};
use sha2::{Digest, Sha256};

const MAX_SEARCH_LIMIT: usize = 50;
const SNIPPET_RADIUS_CHARS: usize = 60;

#[derive(Debug, Clone)]
struct MarkdownSection {
    doc_ref: String,
    title: String,
    content: String,
}

/// 基于单个本地 `.md` 文件的只读背景知识提供器。
#[derive(Debug, Clone)]
pub struct MarkdownContextProvider {
    descriptor: ContextSourceDescriptor,
    sections: Vec<MarkdownSection>,
    full_text: String,
}

impl MarkdownContextProvider {
    /// 从本地磁盘 `.md` 文件加载并构建只读背景提供器。
    ///
    /// # Errors
    ///
    /// 当文件无法读取时返回 [`ContextError::Unavailable`]。
    pub fn from_file(
        source_id: ContextSourceId,
        name: impl Into<String>,
        description: impl Into<String>,
        scope: ContextScope,
        policy_rules: Option<PolicyRuleSet>,
        path: impl AsRef<Path>,
    ) -> Result<Self, ContextError> {
        let path_ref = path.as_ref();
        let markdown = fs::read_to_string(path_ref).map_err(|err| {
            ContextError::Unavailable(format!(
                "无法读取背景 Markdown 文件 {}：{err}",
                path_ref.display()
            ))
        })?;
        Ok(Self::from_markdown(
            source_id,
            name,
            description,
            scope,
            policy_rules,
            markdown,
        ))
    }

    /// 直接基于内存 Markdown 文本构造只读背景提供器（便于测试与嵌入式调用）。
    #[must_use]
    pub fn from_markdown(
        source_id: ContextSourceId,
        name: impl Into<String>,
        description: impl Into<String>,
        scope: ContextScope,
        policy_rules: Option<PolicyRuleSet>,
        markdown: impl Into<String>,
    ) -> Self {
        let name = name.into();
        let description = description.into();
        let full_text = markdown.into();

        let digest = Sha256::digest(full_text.as_bytes());
        let version = format!("sha256-{}", &hex::encode(digest)[..16]);
        let sections = split_markdown_sections(&name, &full_text);

        Self {
            descriptor: ContextSourceDescriptor {
                source_id,
                name,
                version,
                description,
                scope,
                policy_rules,
            },
            sections,
            full_text,
        }
    }

    /// 返回静态背景元信息引用。
    #[must_use]
    pub const fn descriptor(&self) -> &ContextSourceDescriptor {
        &self.descriptor
    }
}

#[async_trait]
impl ContextProvider for MarkdownContextProvider {
    async fn describe(&self) -> Result<ContextSourceDescriptor, ContextError> {
        Ok(self.descriptor.clone())
    }

    async fn bootstrap(&self) -> Result<ContextBootstrap, ContextError> {
        let outline = self
            .sections
            .iter()
            .map(|sec| format!("- [{}] {}", sec.doc_ref, sec.title))
            .collect::<Vec<_>>()
            .join("\n");
        let summary = if self.descriptor.description.trim().is_empty() {
            outline
        } else {
            format!("{}\n{}", self.descriptor.description, outline)
        };
        let entry_doc_refs = self
            .sections
            .iter()
            .map(|sec| sec.doc_ref.clone())
            .collect();

        Ok(ContextBootstrap {
            source_id: self.descriptor.source_id.clone(),
            version: self.descriptor.version.clone(),
            summary,
            entry_doc_refs,
            policy_rules: self.descriptor.policy_rules.clone(),
        })
    }

    async fn search(
        &self,
        query: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<SearchPage, ContextError> {
        let offset = parse_cursor(cursor)?;
        let bounded_limit = limit.clamp(1, MAX_SEARCH_LIMIT);
        let needle = query.trim().to_lowercase();

        let matches: Vec<SearchHit> = self
            .sections
            .iter()
            .filter_map(|sec| match_section(sec, &needle))
            .collect();

        if offset > matches.len() {
            return Err(ContextError::InvalidCursor(format!(
                "检索游标 {offset} 超出命中总数 {}",
                matches.len()
            )));
        }

        let end = (offset + bounded_limit).min(matches.len());
        let has_more = end < matches.len();
        let next_cursor = has_more.then(|| end.to_string());

        Ok(SearchPage {
            items: matches[offset..end].to_vec(),
            has_more,
            next_cursor,
        })
    }

    async fn read(
        &self,
        doc_ref: &str,
        cursor: Option<&str>,
        max_chars: usize,
    ) -> Result<ReadChunk, ContextError> {
        let text = if doc_ref == "full" {
            self.full_text.as_str()
        } else {
            self.sections
                .iter()
                .find(|sec| sec.doc_ref == doc_ref)
                .map(|sec| sec.content.as_str())
                .ok_or_else(|| ContextError::NotFound(doc_ref.to_owned()))?
        };

        let offset = parse_cursor(cursor)?;
        let total_chars = text.chars().count();
        if offset > total_chars {
            return Err(ContextError::InvalidCursor(format!(
                "读取游标 {offset} 超出文档字符总数 {total_chars}"
            )));
        }

        let chunk_len = max_chars.max(1);
        let content: String = text.chars().skip(offset).take(chunk_len).collect();
        let consumed = content.chars().count();
        let next_offset = offset.saturating_add(consumed);
        let truncated = next_offset < total_chars;
        let next_cursor = truncated.then(|| next_offset.to_string());

        Ok(ReadChunk {
            doc_ref: doc_ref.to_owned(),
            content,
            truncated,
            next_cursor,
        })
    }
}

/// 服务端已登记背景来源的元信息条目（用于建单阶段强校验项目背景合法性）。
#[derive(Clone)]
pub struct ContextRegistryEntry {
    /// 背景来源唯一标识。
    pub source_id: ContextSourceId,
    /// 背景作用域（`Global` 或 `Project`）。
    pub scope: ContextScope,
    /// 该背景来源当前是否已启用。
    pub enabled: bool,
    /// 底层只读背景提供器实例。
    pub provider: Arc<dyn ContextProvider>,
}

/// 服务端背景注册表：统一管理已注册全局/项目背景并校验建单所选 `selected_context_sources`。
#[derive(Default, Clone)]
pub struct ContextRegistry {
    entries: HashMap<ContextSourceId, ContextRegistryEntry>,
}

impl std::fmt::Debug for ContextRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContextRegistry")
            .field("count", &self.entries.len())
            .finish()
    }
}

impl ContextRegistry {
    /// 创建空背景注册表。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记一个背景提供器（启用或禁用状态显式记录，以便建单校验给出准确拒绝）。
    pub fn register(
        &mut self,
        source_id: ContextSourceId,
        scope: ContextScope,
        enabled: bool,
        provider: Arc<dyn ContextProvider>,
    ) {
        self.entries.insert(
            source_id.clone(),
            ContextRegistryEntry {
                source_id,
                scope,
                enabled,
                provider,
            },
        );
    }

    /// 返回所有已启用背景条目（用于注册到 `AutopilotEngine`）。
    #[must_use]
    pub fn enabled_entries(&self) -> Vec<&ContextRegistryEntry> {
        self.entries
            .values()
            .filter(|entry| entry.enabled)
            .collect()
    }

    /// 校验建单请求传入的 `selected_context_sources`：
    /// 必须全部存在、已启用、不重复且作用域严格为 [`ContextScope::Project`]。
    ///
    /// # Errors
    ///
    /// 当任一 ID 格式非法、不存在、已禁用、重复或属于 `Global` 作用域时返回中文错误说明。
    pub fn validate_selected_projects(
        &self,
        raw_ids: &[String],
    ) -> Result<Vec<ContextSourceId>, String> {
        let mut validated = Vec::with_capacity(raw_ids.len());
        for raw in raw_ids {
            let source_id =
                ContextSourceId::new(raw).map_err(|err| format!("背景来源 ID 无效：{err}"))?;
            if validated.contains(&source_id) {
                return Err(format!("不允许重复选择项目背景：{source_id}"));
            }
            let Some(entry) = self.entries.get(&source_id) else {
                return Err(format!("指定的项目背景不存在：{source_id}"));
            };
            if !entry.enabled {
                return Err(format!("指定的项目背景已禁用：{source_id}"));
            }
            if entry.scope != ContextScope::Project {
                return Err(format!(
                    "背景 {source_id} 属于全局强制背景（Global），不能作为项目背景手动传入"
                ));
            }
            validated.push(source_id);
        }
        Ok(validated)
    }
}

fn split_markdown_sections(default_title: &str, markdown: &str) -> Vec<MarkdownSection> {
    let mut raw_sections: Vec<(String, String)> = Vec::new();
    let mut current_title = default_title.to_owned();
    let mut current_lines: Vec<&str> = Vec::new();
    let mut saw_heading = false;

    for line in markdown.lines() {
        if let Some(heading) = parse_markdown_heading(line) {
            if saw_heading || !current_lines.iter().all(|l| l.trim().is_empty()) {
                let title = std::mem::take(&mut current_title);
                raw_sections.push((title, current_lines.join("\n")));
                current_lines.clear();
            }
            heading.clone_into(&mut current_title);
            saw_heading = true;
            current_lines.push(line);
        } else {
            current_lines.push(line);
        }
    }

    if !current_lines.is_empty() || raw_sections.is_empty() {
        raw_sections.push((current_title, current_lines.join("\n")));
    }

    raw_sections
        .into_iter()
        .enumerate()
        .map(|(idx, (title, content))| MarkdownSection {
            doc_ref: format!("sec-{idx}"),
            title,
            content,
        })
        .collect()
}

fn parse_markdown_heading(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    let title = rest.trim();
    (!title.is_empty()).then_some(title)
}

fn parse_cursor(cursor: Option<&str>) -> Result<usize, ContextError> {
    match cursor {
        None => Ok(0),
        Some(raw) => raw
            .trim()
            .parse::<usize>()
            .map_err(|_| ContextError::InvalidCursor(format!("游标必须为非负整数：{raw}"))),
    }
}

fn match_section(section: &MarkdownSection, needle_lower: &str) -> Option<SearchHit> {
    if needle_lower.is_empty() {
        return Some(SearchHit {
            doc_ref: section.doc_ref.clone(),
            title: section.title.clone(),
            snippet: section
                .content
                .chars()
                .take(SNIPPET_RADIUS_CHARS * 2)
                .collect(),
            score: Some(1.0),
        });
    }

    let title_lower = section.title.to_lowercase();
    let content_lower = section.content.to_lowercase();
    let in_title = title_lower.contains(needle_lower);
    let in_content = content_lower.contains(needle_lower);
    if !in_title && !in_content {
        return None;
    }

    let snippet = extract_utf8_snippet(&section.content, needle_lower);
    Some(SearchHit {
        doc_ref: section.doc_ref.clone(),
        title: section.title.clone(),
        snippet,
        score: Some(if in_title { 2.0 } else { 1.0 }),
    })
}

fn extract_utf8_snippet(text: &str, needle_lower: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= SNIPPET_RADIUS_CHARS * 2 {
        return text.to_owned();
    }

    let lower_chars: Vec<char> = text.to_lowercase().chars().collect();
    let needle_chars: Vec<char> = needle_lower.chars().collect();
    let match_pos = if needle_chars.is_empty() {
        0
    } else {
        lower_chars
            .windows(needle_chars.len())
            .position(|window| window == needle_chars.as_slice())
            .unwrap_or(0)
    };

    let start = match_pos
        .saturating_sub(SNIPPET_RADIUS_CHARS)
        .min(chars.len());
    let end = (start + SNIPPET_RADIUS_CHARS * 2).min(chars.len());
    chars[start..end].iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn markdown_provider_supports_bootstrap_search_pagination_and_utf8_read() {
        let md = "# 门店收银手册\n简介内容。\n\n## 网络排查\n检查网关与 DNS，包含中文多字节字符：收银机端口 8080 异常排查指南。\n\n## 数据库检查\n核对 PostgreSQL 连接数与只读查询。\n";
        let provider = MarkdownContextProvider::from_markdown(
            ContextSourceId::new("pos-doc").expect("id"),
            "门店手册",
            "只读排查文档",
            ContextScope::Project,
            None,
            md,
        );

        let desc = provider.describe().await.expect("describe");
        assert!(desc.version.starts_with("sha256-"));

        let boot = provider.bootstrap().await.expect("bootstrap");
        assert_eq!(boot.entry_doc_refs.len(), 3);

        let page1 = provider.search("排查", None, 1).await.expect("search p1");
        assert_eq!(page1.items.len(), 1);
        assert_eq!(page1.items[0].doc_ref, "sec-1");

        // 严格按 UTF-8 字符边界分段读取多字节中文，绝不 panic。
        let mut cursor = None;
        let mut reconstructed = String::new();
        loop {
            let chunk = provider
                .read("sec-1", cursor.as_deref(), 7)
                .await
                .expect("read chunk");
            reconstructed.push_str(&chunk.content);
            if !chunk.truncated {
                assert!(chunk.next_cursor.is_none());
                break;
            }
            cursor = chunk.next_cursor;
        }
        assert!(reconstructed.contains("收银机端口 8080 异常排查指南"));
    }

    #[test]
    fn context_registry_rejects_missing_disabled_and_global_sources_in_project_selection() {
        let mut reg = ContextRegistry::new();
        let global = Arc::new(MarkdownContextProvider::from_markdown(
            ContextSourceId::new("global-policy").expect("g"),
            "全局",
            "",
            ContextScope::Global,
            None,
            "# Global",
        ));
        let proj_ok = Arc::new(MarkdownContextProvider::from_markdown(
            ContextSourceId::new("proj-a").expect("p"),
            "项目 A",
            "",
            ContextScope::Project,
            None,
            "# Proj A",
        ));
        let proj_disabled = Arc::new(MarkdownContextProvider::from_markdown(
            ContextSourceId::new("proj-off").expect("po"),
            "禁用项目",
            "",
            ContextScope::Project,
            None,
            "# Off",
        ));

        reg.register(
            ContextSourceId::new("global-policy").expect("g"),
            ContextScope::Global,
            true,
            global,
        );
        reg.register(
            ContextSourceId::new("proj-a").expect("p"),
            ContextScope::Project,
            true,
            proj_ok,
        );
        reg.register(
            ContextSourceId::new("proj-off").expect("po"),
            ContextScope::Project,
            false,
            proj_disabled,
        );

        assert!(
            reg.validate_selected_projects(&["proj-a".to_owned()])
                .is_ok()
        );
        assert!(
            reg.validate_selected_projects(&["global-policy".to_owned()])
                .is_err()
        );
        assert!(
            reg.validate_selected_projects(&["proj-off".to_owned()])
                .is_err()
        );
        assert!(
            reg.validate_selected_projects(&["non-existent".to_owned()])
                .is_err()
        );
    }
}
