//! 本地只读背景知识提供器（Markdown 单文件、目录知识库、JSON/TOML 结构化知识库）与脱敏背景注册表。

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use async_trait::async_trait;
use remoteops_autopilot_core::{
    ContextBootstrap, ContextError, ContextProvider, ContextScope, ContextSourceDescriptor,
    ContextSourceId, PolicyRuleSet, ReadChunk, SearchHit, SearchPage,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::ContextSourceKind;

const MAX_SEARCH_LIMIT: usize = 50;
const SNIPPET_RADIUS_CHARS: usize = 60;

/// 候选背景来源数量硬上限。
pub const MAX_CANDIDATE_CONTEXT_SOURCES: usize = 10;
/// 目录背景来源默认最大文件数护栏。
pub const DEFAULT_DIRECTORY_MAX_FILES: usize = 200;
/// 目录背景来源默认单文件最大字节数护栏（256 KiB）。
pub const DEFAULT_DIRECTORY_MAX_FILE_BYTES: u64 = 256 * 1024;
/// 目录背景来源默认总字节数护栏（4 MiB）。
pub const DEFAULT_DIRECTORY_MAX_TOTAL_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
struct ContextSection {
    doc_ref: String,
    title: String,
    content: String,
}

// ============================================================================
// 1. Markdown 单文件只读背景提供器
// ============================================================================

/// 基于单个本地 `.md` 文件的只读背景知识提供器。
#[derive(Debug, Clone)]
pub struct MarkdownContextProvider {
    descriptor: ContextSourceDescriptor,
    sections: Vec<ContextSection>,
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
        Ok(build_bootstrap(&self.descriptor, &self.sections))
    }

    async fn search(
        &self,
        query: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<SearchPage, ContextError> {
        search_sections(&self.sections, query, cursor, limit)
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
        read_utf8_chunk(doc_ref, text, cursor, max_chars)
    }
}

// ============================================================================
// 2. 本地目录只读背景提供器（安全防穿越 + 硬容量护栏）
// ============================================================================

/// 目录背景来源容量硬护栏配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectoryContextLimits {
    /// 允许扫描加载的最大文件数量（默认 `200`）。
    pub max_files: usize,
    /// 单个文件允许的最大字节数（默认 `256 KiB`）。
    pub max_file_bytes: u64,
    /// 目录内所有已加载文件合计允许的最大字节数（默认 `4 MiB`）。
    pub max_total_bytes: u64,
}

impl Default for DirectoryContextLimits {
    fn default() -> Self {
        Self {
            max_files: DEFAULT_DIRECTORY_MAX_FILES,
            max_file_bytes: DEFAULT_DIRECTORY_MAX_FILE_BYTES,
            max_total_bytes: DEFAULT_DIRECTORY_MAX_TOTAL_BYTES,
        }
    }
}

/// 扫描本地目录中 `.md` / `.txt` / `.json` / `.toml` 文件的只读背景知识提供器。
#[derive(Debug, Clone)]
pub struct DirectoryContextProvider {
    descriptor: ContextSourceDescriptor,
    sections: Vec<ContextSection>,
}

impl DirectoryContextProvider {
    /// 从本地目录安全扫描并构造只读背景提供器。
    ///
    /// 安全守卫：
    /// - 启动时 `canonicalize` 根目录与每个文件/子目录，严格拒绝任何逃逸出根目录的符号链接或 `..` 路径穿越；
    /// - 严格执行 `max_files`、`max_file_bytes`、`max_total_bytes` 硬容量护栏，超限即报错拒绝；
    /// - 按规范化相对路径字典序稳定排序并生成确定性 `sha256-...` 版本号。
    ///
    /// # Errors
    ///
    /// 当目录不可读、存在符号链接越界/路径穿越或超出容量护栏时返回 [`ContextError::Unavailable`]。
    pub fn from_dir(
        source_id: ContextSourceId,
        name: impl Into<String>,
        description: impl Into<String>,
        scope: ContextScope,
        policy_rules: Option<PolicyRuleSet>,
        root_dir: impl AsRef<Path>,
        limits: DirectoryContextLimits,
    ) -> Result<Self, ContextError> {
        let canonical_root = fs::canonicalize(root_dir.as_ref()).map_err(|err| {
            ContextError::Unavailable(format!(
                "无法解析背景目录 {}：{err}",
                root_dir.as_ref().display()
            ))
        })?;
        if !canonical_root.is_dir() {
            return Err(ContextError::Unavailable(
                "指定的目录背景路径并非有效目录".to_owned(),
            ));
        }

        let mut files = collect_directory_files(&canonical_root, limits)?;
        files.sort_by(|a, b| a.0.cmp(&b.0));

        let mut hasher = Sha256::new();
        let mut sections = Vec::with_capacity(files.len());
        for (rel_path, content) in files {
            hasher.update(rel_path.as_bytes());
            hasher.update(b"\0");
            hasher.update(content.as_bytes());
            hasher.update(b"\0");
            sections.push(ContextSection {
                doc_ref: rel_path.clone(),
                title: rel_path,
                content,
            });
        }
        let version = format!("sha256-{}", &hex::encode(hasher.finalize())[..16]);

        Ok(Self {
            descriptor: ContextSourceDescriptor {
                source_id,
                name: name.into(),
                version,
                description: description.into(),
                scope,
                policy_rules,
            },
            sections,
        })
    }

    /// 返回静态背景元信息引用。
    #[must_use]
    pub const fn descriptor(&self) -> &ContextSourceDescriptor {
        &self.descriptor
    }
}

#[async_trait]
impl ContextProvider for DirectoryContextProvider {
    async fn describe(&self) -> Result<ContextSourceDescriptor, ContextError> {
        Ok(self.descriptor.clone())
    }

    async fn bootstrap(&self) -> Result<ContextBootstrap, ContextError> {
        Ok(build_bootstrap(&self.descriptor, &self.sections))
    }

    async fn search(
        &self,
        query: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<SearchPage, ContextError> {
        search_sections(&self.sections, query, cursor, limit)
    }

    async fn read(
        &self,
        doc_ref: &str,
        cursor: Option<&str>,
        max_chars: usize,
    ) -> Result<ReadChunk, ContextError> {
        validate_relative_doc_ref(doc_ref)?;
        let text = self
            .sections
            .iter()
            .find(|sec| sec.doc_ref == doc_ref)
            .map(|sec| sec.content.as_str())
            .ok_or_else(|| ContextError::NotFound(doc_ref.to_owned()))?;
        read_utf8_chunk(doc_ref, text, cursor, max_chars)
    }
}

fn collect_directory_files(
    canonical_root: &Path,
    limits: DirectoryContextLimits,
) -> Result<Vec<(String, String)>, ContextError> {
    let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
    visited_dirs.insert(canonical_root.to_path_buf());

    let mut queue: Vec<PathBuf> = vec![canonical_root.to_path_buf()];
    let mut collected: Vec<(String, String)> = Vec::new();
    let mut total_bytes: u64 = 0;

    while let Some(dir) = queue.pop() {
        let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
            .map_err(|err| ContextError::Unavailable(format!("读取背景目录失败：{err}")))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| ContextError::Unavailable(format!("遍历背景目录项失败：{err}")))?
            .into_iter()
            .map(|entry| entry.path())
            .collect();
        entries.sort();

        for entry_path in entries {
            let sym_meta = fs::symlink_metadata(&entry_path).map_err(|err| {
                ContextError::Unavailable(format!("读取背景文件元数据失败：{err}"))
            })?;
            let canonical_entry = fs::canonicalize(&entry_path).map_err(|err| {
                ContextError::Unavailable(format!(
                    "解析背景文件真实路径失败（可能为悬空符号链接）：{err}"
                ))
            })?;
            if !canonical_entry.starts_with(canonical_root) {
                return Err(ContextError::Unavailable(
                    "检测到指向背景根目录外部的符号链接或路径穿越，已安全拒绝".to_owned(),
                ));
            }
            if sym_meta.file_type().is_symlink() && canonical_entry.is_dir() {
                if !visited_dirs.insert(canonical_entry.clone()) {
                    continue;
                }
                queue.push(canonical_entry);
                continue;
            }
            if canonical_entry.is_dir() {
                if visited_dirs.insert(canonical_entry.clone()) {
                    queue.push(canonical_entry);
                }
                continue;
            }
            if !canonical_entry.is_file() || !is_supported_directory_extension(&canonical_entry) {
                continue;
            }

            let rel_path = normalize_safe_relative_path(canonical_root, &canonical_entry)?;
            let file_len = fs::metadata(&canonical_entry)
                .map_err(|err| ContextError::Unavailable(format!("读取文件大小失败：{err}")))?
                .len();
            if file_len > limits.max_file_bytes {
                return Err(ContextError::Unavailable(format!(
                    "目录背景文件 `{rel_path}` 大小 {file_len} 字节超过单文件上限 {} 字节",
                    limits.max_file_bytes
                )));
            }
            if collected.len() >= limits.max_files {
                return Err(ContextError::Unavailable(format!(
                    "目录背景文件总数超过上限 {}",
                    limits.max_files
                )));
            }
            total_bytes = total_bytes.saturating_add(file_len);
            if total_bytes > limits.max_total_bytes {
                return Err(ContextError::Unavailable(format!(
                    "目录背景总大小 {total_bytes} 字节超过上限 {} 字节",
                    limits.max_total_bytes
                )));
            }

            let content = fs::read_to_string(&canonical_entry).map_err(|err| {
                ContextError::Unavailable(format!("读取目录背景文件 `{rel_path}` 失败：{err}"))
            })?;
            collected.push((rel_path, content));
        }
    }

    Ok(collected)
}

fn is_supported_directory_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "md" | "txt" | "json" | "toml"
    )
}

fn normalize_safe_relative_path(root: &Path, target: &Path) -> Result<String, ContextError> {
    let rel = target
        .strip_prefix(root)
        .map_err(|_| ContextError::Unavailable("检测到背景文件路径越界，已拒绝加载".to_owned()))?;
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(seg) => {
                parts.push(seg.to_string_lossy().into_owned());
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ContextError::Unavailable(
                    "检测到非法相对路径穿越组件，已拒绝加载".to_owned(),
                ));
            }
            Component::CurDir => {}
        }
    }
    if parts.is_empty() {
        return Err(ContextError::Unavailable("相对路径为空".to_owned()));
    }
    Ok(parts.join("/"))
}

fn validate_relative_doc_ref(doc_ref: &str) -> Result<(), ContextError> {
    if doc_ref.is_empty()
        || doc_ref.starts_with('/')
        || doc_ref.starts_with('\\')
        || doc_ref.contains("..")
    {
        return Err(ContextError::NotFound(doc_ref.to_owned()));
    }
    Ok(())
}

// ============================================================================
// 3. 结构化 JSON / TOML 单文件只读背景提供器（零新增 Crate）
// ============================================================================

/// 基于单个 `.json` 或 `.toml` 文件的结构化只读背景知识提供器。
#[derive(Debug, Clone)]
pub struct StructuredContextProvider {
    descriptor: ContextSourceDescriptor,
    sections: Vec<ContextSection>,
    full_text: String,
}

impl StructuredContextProvider {
    /// 从本地 `.json` 或 `.toml` 文件加载并构建结构化只读背景提供器。
    ///
    /// # Errors
    ///
    /// 当扩展名不受支持、文件不可读或结构化内容解析失败时返回 [`ContextError::Unavailable`]。
    pub fn from_file(
        source_id: ContextSourceId,
        name: impl Into<String>,
        description: impl Into<String>,
        scope: ContextScope,
        policy_rules: Option<PolicyRuleSet>,
        path: impl AsRef<Path>,
    ) -> Result<Self, ContextError> {
        let path_ref = path.as_ref();
        let ext = path_ref
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let raw = fs::read_to_string(path_ref).map_err(|err| {
            ContextError::Unavailable(format!(
                "无法读取结构化背景文件 {}：{err}",
                path_ref.display()
            ))
        })?;
        match ext.as_str() {
            "json" => Self::from_json_str(source_id, name, description, scope, policy_rules, &raw),
            "toml" => Self::from_toml_str(source_id, name, description, scope, policy_rules, &raw),
            _ => Err(ContextError::Unavailable(format!(
                "结构化背景仅支持 .json 或 .toml 文件，不支持 `.{ext}`"
            ))),
        }
    }

    /// 从 JSON 字符串构建结构化只读背景提供器。
    ///
    /// # Errors
    ///
    /// 当 JSON 解析失败时返回 [`ContextError::Unavailable`]。
    pub fn from_json_str(
        source_id: ContextSourceId,
        name: impl Into<String>,
        description: impl Into<String>,
        scope: ContextScope,
        policy_rules: Option<PolicyRuleSet>,
        raw_json: &str,
    ) -> Result<Self, ContextError> {
        let value: serde_json::Value = serde_json::from_str(raw_json)
            .map_err(|err| ContextError::Unavailable(format!("解析 JSON 背景失败：{err}")))?;
        Ok(Self::from_json_value(
            source_id,
            name,
            description,
            scope,
            policy_rules,
            &value,
        ))
    }

    /// 从 TOML 字符串构建结构化只读背景提供器。
    ///
    /// # Errors
    ///
    /// 当 TOML 解析或转换失败时返回 [`ContextError::Unavailable`]。
    pub fn from_toml_str(
        source_id: ContextSourceId,
        name: impl Into<String>,
        description: impl Into<String>,
        scope: ContextScope,
        policy_rules: Option<PolicyRuleSet>,
        raw_toml: &str,
    ) -> Result<Self, ContextError> {
        let parsed: toml::Value = toml::from_str(raw_toml)
            .map_err(|err| ContextError::Unavailable(format!("解析 TOML 背景失败：{err}")))?;
        let value = serde_json::to_value(parsed)
            .map_err(|err| ContextError::Unavailable(format!("转换 TOML 结构失败：{err}")))?;
        Ok(Self::from_json_value(
            source_id,
            name,
            description,
            scope,
            policy_rules,
            &value,
        ))
    }

    fn from_json_value(
        source_id: ContextSourceId,
        name: impl Into<String>,
        description: impl Into<String>,
        scope: ContextScope,
        policy_rules: Option<PolicyRuleSet>,
        value: &serde_json::Value,
    ) -> Self {
        let name = name.into();
        let description = description.into();
        let sections = build_structured_sections(&name, value);
        let full_text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());

        let mut hasher = Sha256::new();
        for sec in &sections {
            hasher.update(sec.doc_ref.as_bytes());
            hasher.update(b"\0");
            hasher.update(sec.content.as_bytes());
            hasher.update(b"\0");
        }
        let version = format!("sha256-{}", &hex::encode(hasher.finalize())[..16]);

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
impl ContextProvider for StructuredContextProvider {
    async fn describe(&self) -> Result<ContextSourceDescriptor, ContextError> {
        Ok(self.descriptor.clone())
    }

    async fn bootstrap(&self) -> Result<ContextBootstrap, ContextError> {
        Ok(build_bootstrap(&self.descriptor, &self.sections))
    }

    async fn search(
        &self,
        query: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<SearchPage, ContextError> {
        search_sections(&self.sections, query, cursor, limit)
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
        read_utf8_chunk(doc_ref, text, cursor, max_chars)
    }
}

fn build_structured_sections(
    default_title: &str,
    value: &serde_json::Value,
) -> Vec<ContextSection> {
    match value {
        serde_json::Value::Object(map) => {
            if map.is_empty() {
                return vec![ContextSection {
                    doc_ref: "root".to_owned(),
                    title: default_title.to_owned(),
                    content: "{}".to_owned(),
                }];
            }
            // serde_json::Map 默认有序（BTreeMap），按 key 字典序稳定产出。
            map.iter()
                .map(|(key, val)| ContextSection {
                    doc_ref: format!("key:{key}"),
                    title: key.clone(),
                    content: serde_json::to_string_pretty(val).unwrap_or_else(|_| val.to_string()),
                })
                .collect()
        }
        serde_json::Value::Array(items) => {
            if items.is_empty() {
                return vec![ContextSection {
                    doc_ref: "root".to_owned(),
                    title: default_title.to_owned(),
                    content: "[]".to_owned(),
                }];
            }
            items
                .iter()
                .enumerate()
                .map(|(idx, item)| {
                    let label = item
                        .as_object()
                        .and_then(|obj| {
                            obj.get("name")
                                .or_else(|| obj.get("title"))
                                .or_else(|| obj.get("id"))
                        })
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let title = match label {
                        Some(name) => format!("item-{idx}: {name}"),
                        None => format!("item-{idx}"),
                    };
                    ContextSection {
                        doc_ref: format!("item-{idx}"),
                        title,
                        content: serde_json::to_string_pretty(item)
                            .unwrap_or_else(|_| item.to_string()),
                    }
                })
                .collect()
        }
        other => vec![ContextSection {
            doc_ref: "root".to_owned(),
            title: default_title.to_owned(),
            content: other.to_string(),
        }],
    }
}

// ============================================================================
// 4. 服务端脱敏背景目录与注册表
// ============================================================================

/// 对外暴露的脱敏背景来源目录项（绝不含本地文件路径）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextCatalogEntry {
    /// 背景来源唯一标识。
    pub source_id: ContextSourceId,
    /// 展示名称。
    pub name: String,
    /// 背景来源类型（`markdown` / `directory` / `structured`）。
    pub kind: ContextSourceKind,
    /// 作用域（`global` / `project`）。
    pub scope: ContextScope,
    /// 确定性内容版本号（`sha256-...`）。
    pub version: String,
    /// 简要说明。
    pub description: String,
    /// 是否启用。
    pub enabled: bool,
    /// 是否附带策略约束规则。
    pub has_policy_rules: bool,
}

/// 服务端已登记背景来源的元信息条目（用于建单/确认强校验与脱敏目录输出）。
#[derive(Clone)]
pub struct ContextRegistryEntry {
    /// 背景来源唯一标识。
    pub source_id: ContextSourceId,
    /// 背景来源类型。
    pub kind: ContextSourceKind,
    /// 背景作用域（`Global` 或 `Project`）。
    pub scope: ContextScope,
    /// 该背景来源当前是否已启用。
    pub enabled: bool,
    /// 静态脱敏描述元信息（不含路径）。
    pub descriptor: ContextSourceDescriptor,
    /// 底层只读背景提供器实例。
    pub provider: Arc<dyn ContextProvider>,
}

/// 服务端背景注册表：统一管理已注册全局/项目背景并校验项目选择与候选列表。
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

    /// 兼容旧调用方的简化登记方法（默认类型为 `ContextSourceKind::Markdown`）。
    pub fn register(
        &mut self,
        source_id: ContextSourceId,
        scope: ContextScope,
        enabled: bool,
        provider: Arc<dyn ContextProvider>,
    ) {
        let name = source_id.to_string();
        let descriptor = ContextSourceDescriptor {
            source_id,
            name,
            version: "unknown".to_owned(),
            description: String::new(),
            scope,
            policy_rules: None,
        };
        self.register_with_metadata(ContextSourceKind::Markdown, descriptor, enabled, provider);
    }

    /// 登记带完整静态描述与类型的只读背景提供器（不含本地文件路径）。
    pub fn register_with_metadata(
        &mut self,
        kind: ContextSourceKind,
        descriptor: ContextSourceDescriptor,
        enabled: bool,
        provider: Arc<dyn ContextProvider>,
    ) {
        let source_id = descriptor.source_id.clone();
        let scope = descriptor.scope;
        self.entries.insert(
            source_id.clone(),
            ContextRegistryEntry {
                source_id,
                kind,
                scope,
                enabled,
                descriptor,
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

    /// 返回按 `source_id` 字典序稳定排列的脱敏背景目录清单（绝不含本地文件路径）。
    #[must_use]
    pub fn list_catalog_entries(&self) -> Vec<ContextCatalogEntry> {
        let mut entries: Vec<ContextCatalogEntry> = self
            .entries
            .values()
            .map(|entry| ContextCatalogEntry {
                source_id: entry.source_id.clone(),
                name: entry.descriptor.name.clone(),
                kind: entry.kind,
                scope: entry.scope,
                version: entry.descriptor.version.clone(),
                description: entry.descriptor.description.clone(),
                enabled: entry.enabled,
                has_policy_rules: entry.descriptor.policy_rules.is_some(),
            })
            .collect();
        entries.sort_by(|a, b| a.source_id.as_str().cmp(b.source_id.as_str()));
        entries
    }

    /// 预计算在当前已启用 `Global` 背景与指定 `Project` 背景下，是否触发禁止数据外发策略。
    #[must_use]
    pub fn forbids_external_data_egress(
        &self,
        server_global_rules: &PolicyRuleSet,
        selected_projects: &[ContextSourceId],
    ) -> bool {
        if server_global_rules.forbid_external_data_egress {
            return true;
        }
        for entry in self.entries.values() {
            if !entry.enabled {
                continue;
            }
            let applies = match entry.scope {
                ContextScope::Global => true,
                ContextScope::Project => selected_projects.contains(&entry.source_id),
            };
            if applies
                && entry
                    .descriptor
                    .policy_rules
                    .as_ref()
                    .is_some_and(|rules| rules.forbid_external_data_egress)
            {
                return true;
            }
        }
        false
    }

    /// 校验建单或确认请求传入的 `selected_context_sources`：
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

    /// 校验建单传入的 `candidate_context_sources`（上限最多 10 个，全部须为已启用且不重复的 `Project` 背景）。
    ///
    /// # Errors
    ///
    /// 当数量超过上限或任一候选 ID 校验失败时返回中文错误说明。
    pub fn validate_candidate_projects(
        &self,
        raw_ids: &[String],
    ) -> Result<Vec<ContextSourceId>, String> {
        if raw_ids.len() > MAX_CANDIDATE_CONTEXT_SOURCES {
            return Err(format!(
                "候选项目背景数量最多允许 {MAX_CANDIDATE_CONTEXT_SOURCES} 个，当前传入 {} 个",
                raw_ids.len()
            ));
        }
        self.validate_selected_projects(raw_ids)
    }
}

// ============================================================================
// 通用分段、检索与 UTF-8 安全读取辅助函数
// ============================================================================

fn build_bootstrap(
    descriptor: &ContextSourceDescriptor,
    sections: &[ContextSection],
) -> ContextBootstrap {
    let outline = sections
        .iter()
        .map(|sec| format!("- [{}] {}", sec.doc_ref, sec.title))
        .collect::<Vec<_>>()
        .join("\n");
    let summary = if descriptor.description.trim().is_empty() {
        outline
    } else {
        format!("{}\n{}", descriptor.description, outline)
    };
    let entry_doc_refs = sections.iter().map(|sec| sec.doc_ref.clone()).collect();

    ContextBootstrap {
        source_id: descriptor.source_id.clone(),
        version: descriptor.version.clone(),
        summary,
        entry_doc_refs,
        policy_rules: descriptor.policy_rules.clone(),
    }
}

fn search_sections(
    sections: &[ContextSection],
    query: &str,
    cursor: Option<&str>,
    limit: usize,
) -> Result<SearchPage, ContextError> {
    let offset = parse_cursor(cursor)?;
    let bounded_limit = limit.clamp(1, MAX_SEARCH_LIMIT);
    let needle = query.trim().to_lowercase();

    let matches: Vec<SearchHit> = sections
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

fn read_utf8_chunk(
    doc_ref: &str,
    text: &str,
    cursor: Option<&str>,
    max_chars: usize,
) -> Result<ReadChunk, ContextError> {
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

fn split_markdown_sections(default_title: &str, markdown: &str) -> Vec<ContextSection> {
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
        .map(|(idx, (title, content))| ContextSection {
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

fn match_section(section: &ContextSection, needle_lower: &str) -> Option<SearchHit> {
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

    #[tokio::test]
    async fn directory_provider_supports_pagination_utf8_limits_and_symlink_escape_rejection() {
        let root = tempfile::tempdir().expect("root dir");
        let sub = root.path().join("runbooks");
        fs::create_dir_all(&sub).expect("create sub");
        fs::write(
            sub.join("01-network.md"),
            "# 网络排查\n检查门店网关与中文多字节日志输出：核心交换机端口正常。",
        )
        .expect("write md");
        fs::write(sub.join("02-service.txt"), "服务排查：核对进程存活。").expect("write txt");
        fs::write(root.path().join("config.toml"), "[service]\nport = 8080\n").expect("write toml");
        fs::write(root.path().join("ignored.bin"), [0u8, 1, 2, 3]).expect("write bin");

        let provider = DirectoryContextProvider::from_dir(
            ContextSourceId::new("kb-dir").expect("id"),
            "目录知识库",
            "多文档目录",
            ContextScope::Project,
            None,
            root.path(),
            DirectoryContextLimits::default(),
        )
        .expect("directory load should succeed");

        let desc = provider.describe().await.expect("describe");
        assert!(desc.version.starts_with("sha256-"));

        // 字典序稳定排列，且忽略非白名单扩展名。
        let boot = provider.bootstrap().await.expect("bootstrap");
        assert_eq!(
            boot.entry_doc_refs,
            vec![
                "config.toml".to_owned(),
                "runbooks/01-network.md".to_owned(),
                "runbooks/02-service.txt".to_owned(),
            ]
        );

        // 游标分页检索。
        let p1 = provider.search("排查", None, 1).await.expect("p1");
        assert_eq!(p1.items.len(), 1);
        assert!(p1.has_more);
        let p2 = provider
            .search("排查", p1.next_cursor.as_deref(), 1)
            .await
            .expect("p2");
        assert_eq!(p2.items.len(), 1);
        assert!(!p2.has_more);

        // 中文 UTF-8 字符边界安全分段读取 + 拒绝 `..` 穿越。
        assert!(matches!(
            provider.read("../outside.md", None, 64).await,
            Err(ContextError::NotFound(_))
        ));
        let mut cursor = None;
        let mut joined = String::new();
        loop {
            let chunk = provider
                .read("runbooks/01-network.md", cursor.as_deref(), 5)
                .await
                .expect("read");
            joined.push_str(&chunk.content);
            if !chunk.truncated {
                break;
            }
            cursor = chunk.next_cursor;
        }
        assert!(joined.contains("核心交换机端口正常"));
    }

    #[test]
    fn directory_provider_enforces_capacity_limits_and_symlink_escape_rejection() {
        let root = tempfile::tempdir().expect("root dir");
        fs::write(
            root.path().join("a.md"),
            "# 文档 A\n包含足够多的字节触发超限检查",
        )
        .expect("a");
        fs::write(root.path().join("b.txt"), "文档 B").expect("b");
        fs::write(root.path().join("c.toml"), "k = 1\n").expect("c");

        let tiny_file_limit = DirectoryContextLimits {
            max_file_bytes: 8,
            ..DirectoryContextLimits::default()
        };
        assert!(
            DirectoryContextProvider::from_dir(
                ContextSourceId::new("kb-tiny").expect("id"),
                "超限测试",
                "",
                ContextScope::Project,
                None,
                root.path(),
                tiny_file_limit,
            )
            .is_err()
        );

        let tiny_count_limit = DirectoryContextLimits {
            max_files: 2,
            ..DirectoryContextLimits::default()
        };
        assert!(
            DirectoryContextProvider::from_dir(
                ContextSourceId::new("kb-count").expect("id"),
                "文件数超限",
                "",
                ContextScope::Project,
                None,
                root.path(),
                tiny_count_limit,
            )
            .is_err()
        );

        let outside = tempfile::tempdir().expect("outside");
        let secret_file = outside.path().join("secret.md");
        fs::write(&secret_file, "TOP SECRET OUTSIDE").expect("write outside");
        assert!(normalize_safe_relative_path(root.path(), &secret_file).is_err());

        let link_path = root.path().join("escape.md");
        #[cfg(unix)]
        let symlink_created = std::os::unix::fs::symlink(&secret_file, &link_path).is_ok();
        #[cfg(windows)]
        let symlink_created = std::os::windows::fs::symlink_file(&secret_file, &link_path).is_ok();
        if symlink_created {
            let escaped = DirectoryContextProvider::from_dir(
                ContextSourceId::new("kb-escape").expect("id"),
                "逃逸测试",
                "",
                ContextScope::Project,
                None,
                root.path(),
                DirectoryContextLimits::default(),
            );
            assert!(escaped.is_err(), "指向根目录外的符号链接必须被严格拒绝");
        }
    }

    #[tokio::test]
    async fn structured_provider_supports_json_and_toml_sections_and_utf8_read() {
        let json_raw = r#"{
            "database": { "host": "10.0.0.10", "note": "主库只读实例配置" },
            "gateway": { "port": 443, "timeout_ms": 5000 }
        }"#;
        let json_provider = StructuredContextProvider::from_json_str(
            ContextSourceId::new("struct-json").expect("id"),
            "架构 JSON",
            "结构化服务目录",
            ContextScope::Project,
            None,
            json_raw,
        )
        .expect("json load");
        let boot = json_provider.bootstrap().await.expect("boot");
        assert_eq!(
            boot.entry_doc_refs,
            vec!["key:database".to_owned(), "key:gateway".to_owned()]
        );
        let hits = json_provider
            .search("主库只读", None, 10)
            .await
            .expect("search");
        assert_eq!(hits.items.len(), 1);
        assert_eq!(hits.items[0].doc_ref, "key:database");
        let chunk = json_provider
            .read("key:database", None, 200)
            .await
            .expect("read");
        assert!(chunk.content.contains("10.0.0.10"));

        let toml_raw = r#"
[[services]]
name = "收银网关"
port = 8080

[[services]]
name = "对账引擎"
port = 9090
"#;
        let toml_provider = StructuredContextProvider::from_toml_str(
            ContextSourceId::new("struct-toml").expect("id"),
            "架构 TOML",
            "结构化 TOML 清单",
            ContextScope::Project,
            None,
            toml_raw,
        )
        .expect("toml load");
        assert!(toml_provider.descriptor().version.starts_with("sha256-"));
        let toml_hits = toml_provider.search("9090", None, 5).await.expect("search");
        assert_eq!(toml_hits.items.len(), 1);
        assert_eq!(toml_hits.items[0].doc_ref, "key:services");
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

        reg.register_with_metadata(
            ContextSourceKind::Markdown,
            global.descriptor().clone(),
            true,
            global,
        );
        reg.register_with_metadata(
            ContextSourceKind::Markdown,
            proj_ok.descriptor().clone(),
            true,
            proj_ok,
        );
        reg.register_with_metadata(
            ContextSourceKind::Markdown,
            proj_disabled.descriptor().clone(),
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

        let catalog = reg.list_catalog_entries();
        assert_eq!(catalog.len(), 3);
        let serialized = serde_json::to_string(&catalog).expect("json");
        assert!(!serialized.contains("path"));
    }
}
