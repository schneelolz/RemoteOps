//! 受保护的本地磁盘图片附件存储（实现 `AttachmentLoader`）。
//!
//! 安全保证：
//! - 仅接受白名单图片 MIME（`image/png`、`image/jpeg`、`image/webp`、`image/gif`）并核验文件头魔数一致；
//! - 体积硬上限 `<= MAX_IMAGE_BYTES`（10 MiB）且非空；
//! - 随机 UUID v4 文件名彻底杜绝路径穿越，Unix 下强制目录 `0700`、文件 `0600`；
//! - 单条消息去重且不超过 `MAX_IMAGES_PER_REQUEST`（5 张），严格防止跨工单越权引用已绑定附件；
//! - 孤儿 TTL 清理仅删除超过 TTL 且未绑定任何工单的附件，绝不误删活动或历史工单引用的文件。

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    sync::Mutex,
};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use remoteops_ai::{ImageInput, MAX_IMAGE_BYTES, MAX_IMAGES_PER_REQUEST};
use remoteops_autopilot_core::{AttachmentRef, ModelError, TicketId};
use remoteops_autopilot_remoteops::AttachmentLoader;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

const INDEX_FILE_NAME: &str = "index.json";

/// 附件存储与绑定校验错误。
#[derive(Debug, Error)]
pub enum AttachmentError {
    /// 声明的 MIME 不在允许的图片白名单中。
    #[error("不支持的附件类型：{0}（仅支持 image/png、image/jpeg、image/webp、image/gif）")]
    UnsupportedMediaType(String),
    /// 上传内容为空。
    #[error("上传图片内容不能为空")]
    EmptyPayload,
    /// 图片体积超过硬上限。
    #[error("图片大小 {actual} 字节超过上限 {max} 字节")]
    TooLarge {
        /// 实际字节数。
        actual: usize,
        /// 允许的最大字节数。
        max: usize,
    },
    /// 文件头魔数或图像结构不合法。
    #[error("图片内容校验失败：{0}")]
    InvalidImage(String),
    /// 单条消息附件数量超出上限。
    #[error("单条消息最多允许附带 {max} 张图片，当前请求包含 {actual} 张")]
    TooManyAttachments {
        /// 实际引用数量。
        actual: usize,
        /// 单条消息最大数量。
        max: usize,
    },
    /// 单条消息内重复引用了同一附件 ID。
    #[error("单条消息内不允许重复引用附件 ID：{0}")]
    DuplicateAttachmentId(String),
    /// 附件 ID 不存在或格式非法。
    #[error("未找到附件：{0}")]
    NotFound(String),
    /// 附件已绑定给其他工单，禁止跨工单越权引用。
    #[error("附件 {0} 已绑定给其他工单，拒绝越权引用")]
    BoundToAnotherTicket(String),
    /// 本地磁盘读写故障。
    #[error("附件磁盘存储错误：{0}")]
    Io(String),
}

/// 持久化在 `index.json` 中的单条附件元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentMetadata {
    /// 附件随机 UUID v4 唯一标识。
    pub id: String,
    /// 归一化后的图片 MIME 类型。
    pub media_type: String,
    /// 原始字节长度。
    pub byte_len: u64,
    /// 已绑定的所属工单 ID（未绑定为 `None`）。
    pub bound_ticket_id: Option<TicketId>,
    /// 上传创建时间（UTC）。
    pub created_at: DateTime<Utc>,
}

impl AttachmentMetadata {
    /// 转换为核心契约 [`AttachmentRef`]。
    #[must_use]
    pub fn to_ref(&self) -> AttachmentRef {
        AttachmentRef {
            id: self.id.clone(),
            media_type: self.media_type.clone(),
            byte_len: self.byte_len,
        }
    }
}

/// `validate_and_bind` 成功后的结果，包含引用清单及本次新绑定的 ID（用于建单失败时回滚）。
#[derive(Debug, Clone)]
pub struct BoundAttachments {
    /// 供引擎写入事件的脱敏附件引用列表。
    pub refs: Vec<AttachmentRef>,
    /// 本次调用由 `None` 新绑定到目标工单的附件 ID 列表。
    pub newly_bound_ids: Vec<String>,
}

/// 受保护的本地磁盘图片附件存储，同时实现 [`AttachmentLoader`]。
pub struct DiskAttachmentStore {
    // 附件存放根目录（Unix 权限 0700）。
    root_dir: PathBuf,
    // 内存元数据索引（变更时原子写回 index.json）。
    index: Mutex<HashMap<String, AttachmentMetadata>>,
}

impl std::fmt::Debug for DiskAttachmentStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiskAttachmentStore")
            .field("root_dir", &self.root_dir)
            .finish_non_exhaustive()
    }
}

impl DiskAttachmentStore {
    /// 打开或初始化本地磁盘附件存储目录（不存在时自动创建并设置严格权限）。
    ///
    /// # Errors
    ///
    /// 当目录创建、权限设置或已有索引读取失败时返回 [`AttachmentError`]。
    pub fn open(root_dir: impl AsRef<Path>) -> Result<Self, AttachmentError> {
        let root = root_dir.as_ref().to_path_buf();
        ensure_private_dir(&root)?;

        let index_path = root.join(INDEX_FILE_NAME);
        let entries = if index_path.exists() {
            let raw = fs::read_to_string(&index_path)
                .map_err(|err| AttachmentError::Io(format!("读取附件索引失败：{err}")))?;
            let list: Vec<AttachmentMetadata> = serde_json::from_str(&raw)
                .map_err(|err| AttachmentError::Io(format!("解析附件索引失败：{err}")))?;
            list.into_iter()
                .map(|meta| (meta.id.clone(), meta))
                .collect()
        } else {
            HashMap::new()
        };

        Ok(Self {
            root_dir: root,
            index: Mutex::new(entries),
        })
    }

    /// 校验并安全落盘原始图片二进制，返回脱敏 [`AttachmentRef`]。
    ///
    /// # Errors
    ///
    /// 当 MIME 不在白名单、体积为空或超限、魔数不匹配或磁盘落盘失败时返回 [`AttachmentError`]。
    pub fn store_upload(
        &self,
        raw_content_type: &str,
        bytes: &[u8],
    ) -> Result<AttachmentRef, AttachmentError> {
        self.store_upload_at(raw_content_type, bytes, Utc::now())
    }

    /// 使用显式时间戳校验并落盘图片附件（便于孤儿 TTL 清理的确定性测试）。
    ///
    /// # Errors
    ///
    /// 同 [`Self::store_upload`]。
    pub fn store_upload_at(
        &self,
        raw_content_type: &str,
        bytes: &[u8],
        created_at: DateTime<Utc>,
    ) -> Result<AttachmentRef, AttachmentError> {
        let mime = normalize_and_validate_mime(raw_content_type)?;
        if bytes.is_empty() {
            return Err(AttachmentError::EmptyPayload);
        }
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(AttachmentError::TooLarge {
                actual: bytes.len(),
                max: MAX_IMAGE_BYTES,
            });
        }
        if !matches_magic_bytes(mime, bytes) {
            return Err(AttachmentError::InvalidImage(format!(
                "文件头魔数与声明的 {mime} 类型不一致"
            )));
        }

        // 复用 remoteops_ai::ImageInput::from_bytes 执行统一契约校验。
        let _validated = ImageInput::from_bytes(mime, bytes)
            .map_err(|err| AttachmentError::InvalidImage(err.to_string()))?;

        let id = Uuid::new_v4().to_string();
        let file_path = self.attachment_file_path(&id)?;
        write_private_file_atomic(&file_path, bytes)?;

        let byte_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let meta = AttachmentMetadata {
            id: id.clone(),
            media_type: mime.to_owned(),
            byte_len,
            bound_ticket_id: None,
            created_at,
        };
        let attachment_ref = meta.to_ref();

        let mut guard = self.lock_index();
        guard.insert(id, meta);
        self.persist_index_locked(&guard)?;

        Ok(attachment_ref)
    }

    /// 校验附件 ID 列表并将其原子绑定到目标工单。
    ///
    /// 依次强校验：
    /// 1. 单条消息不超过 [`MAX_IMAGES_PER_REQUEST`]（5 张）；
    /// 2. 单条消息内拒绝重复附件 ID；
    /// 3. 所有 ID 均存在且磁盘文件存在；
    /// 4. 未绑定给其他工单（允许绑定新附件或重复引用本工单已有附件）。
    ///
    /// # Errors
    ///
    /// 当任一约束不满足时整批拒绝，不修改任何绑定状态。
    pub fn validate_and_bind(
        &self,
        attachment_ids: &[String],
        ticket_id: &TicketId,
    ) -> Result<BoundAttachments, AttachmentError> {
        if attachment_ids.is_empty() {
            return Ok(BoundAttachments {
                refs: Vec::new(),
                newly_bound_ids: Vec::new(),
            });
        }
        if attachment_ids.len() > MAX_IMAGES_PER_REQUEST {
            return Err(AttachmentError::TooManyAttachments {
                actual: attachment_ids.len(),
                max: MAX_IMAGES_PER_REQUEST,
            });
        }

        let mut seen = HashSet::with_capacity(attachment_ids.len());
        for id in attachment_ids {
            if !seen.insert(id.as_str()) {
                return Err(AttachmentError::DuplicateAttachmentId(id.clone()));
            }
        }

        let mut guard = self.lock_index();
        let mut refs = Vec::with_capacity(attachment_ids.len());
        let mut newly_bound_ids = Vec::new();

        for id in attachment_ids {
            let path = self.attachment_file_path(id)?;
            let Some(meta) = guard.get(id) else {
                return Err(AttachmentError::NotFound(id.clone()));
            };
            if !path.is_file() {
                return Err(AttachmentError::NotFound(id.clone()));
            }
            if let Some(owner) = &meta.bound_ticket_id
                && owner != ticket_id
            {
                return Err(AttachmentError::BoundToAnotherTicket(id.clone()));
            }
            if meta.bound_ticket_id.is_none() {
                newly_bound_ids.push(id.clone());
            }
            refs.push(meta.to_ref());
        }

        if !newly_bound_ids.is_empty() {
            for id in &newly_bound_ids {
                if let Some(meta) = guard.get_mut(id) {
                    meta.bound_ticket_id = Some(ticket_id.clone());
                }
            }
            self.persist_index_locked(&guard)?;
        }

        Ok(BoundAttachments {
            refs,
            newly_bound_ids,
        })
    }

    /// 当建单或回复提交失败时，回滚本次新绑定的附件归属（不影响工单此前已绑定的附件）。
    pub fn rollback_binding(&self, newly_bound_ids: &[String], ticket_id: &TicketId) {
        if newly_bound_ids.is_empty() {
            return;
        }
        let mut guard = self.lock_index();
        let mut changed = false;
        for id in newly_bound_ids {
            if let Some(meta) = guard.get_mut(id)
                && meta.bound_ticket_id.as_ref() == Some(ticket_id)
            {
                meta.bound_ticket_id = None;
                changed = true;
            }
        }
        if changed {
            let _ = self.persist_index_locked(&guard);
        }
    }

    /// 清理超过 `ttl` 且**未绑定到任何工单**的孤儿附件文件，绝不删除已被工单引用的附件。
    ///
    /// 返回本次成功清理的孤儿附件数量。
    ///
    /// # Errors
    ///
    /// 当索引持久化失败时返回 [`AttachmentError`]。
    pub fn cleanup_expired_orphans(
        &self,
        ttl: Duration,
        now: DateTime<Utc>,
    ) -> Result<usize, AttachmentError> {
        let mut guard = self.lock_index();
        let expired_ids: Vec<String> = guard
            .iter()
            .filter(|(_, meta)| {
                meta.bound_ticket_id.is_none() && now.signed_duration_since(meta.created_at) >= ttl
            })
            .map(|(id, _)| id.clone())
            .collect();

        if expired_ids.is_empty() {
            return Ok(0);
        }

        for id in &expired_ids {
            guard.remove(id);
            if let Ok(path) = self.attachment_file_path(id) {
                let _ = fs::remove_file(path);
            }
        }
        self.persist_index_locked(&guard)?;
        Ok(expired_ids.len())
    }

    /// 查询单条附件元数据副本（供观测与测试验证）。
    #[must_use]
    pub fn get_metadata(&self, id: &str) -> Option<AttachmentMetadata> {
        self.lock_index().get(id).cloned()
    }

    /// 返回指定附件 ID 对应的安全磁盘路径（严格要求合法 UUID，彻底防路径穿越）。
    ///
    /// # Errors
    ///
    /// 当 `id` 不是合法 UUID 时返回 [`AttachmentError::NotFound`]。
    pub fn attachment_file_path(&self, id: &str) -> Result<PathBuf, AttachmentError> {
        let uuid = Uuid::parse_str(id).map_err(|_| AttachmentError::NotFound(id.to_owned()))?;
        Ok(self.root_dir.join(format!("{uuid}.bin")))
    }

    fn lock_index(&self) -> std::sync::MutexGuard<'_, HashMap<String, AttachmentMetadata>> {
        self.index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn persist_index_locked(
        &self,
        map: &HashMap<String, AttachmentMetadata>,
    ) -> Result<(), AttachmentError> {
        let mut entries: Vec<&AttachmentMetadata> = map.values().collect();
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        let json = serde_json::to_vec_pretty(&entries)
            .map_err(|err| AttachmentError::Io(format!("序列化附件索引失败：{err}")))?;
        let index_path = self.root_dir.join(INDEX_FILE_NAME);
        write_private_file_atomic(&index_path, &json)
    }
}

#[async_trait]
impl AttachmentLoader for DiskAttachmentStore {
    async fn load_image(&self, attachment: &AttachmentRef) -> Result<ImageInput, ModelError> {
        let (path, expected_mime) = {
            let guard = self.lock_index();
            let meta = guard.get(&attachment.id).ok_or_else(|| {
                ModelError::Internal(format!("未找到附件 {} 的元数据记录", attachment.id))
            })?;
            let path = self
                .attachment_file_path(&attachment.id)
                .map_err(|err| ModelError::Internal(err.to_string()))?;
            (path, meta.media_type.clone())
        };

        let bytes = tokio::task::spawn_blocking(move || fs::read(&path))
            .await
            .map_err(|err| ModelError::Internal(format!("读取附件阻塞任务失败：{err}")))?
            .map_err(|err| ModelError::Internal(format!("读取附件磁盘文件失败：{err}")))?;

        if !matches_magic_bytes(&expected_mime, &bytes) {
            return Err(ModelError::Internal(format!(
                "附件 {} 磁盘内容与记录类型 {expected_mime} 魔数不匹配",
                attachment.id
            )));
        }

        ImageInput::from_bytes(&expected_mime, &bytes)
            .map_err(|err| ModelError::Internal(format!("构造模型图像输入失败：{err}")))
    }
}

fn normalize_and_validate_mime(raw: &str) -> Result<&'static str, AttachmentError> {
    let primary = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match primary.as_str() {
        "image/png" => Ok("image/png"),
        "image/jpeg" => Ok("image/jpeg"),
        "image/webp" => Ok("image/webp"),
        "image/gif" => Ok("image/gif"),
        _ => Err(AttachmentError::UnsupportedMediaType(raw.to_owned())),
    }
}

fn matches_magic_bytes(mime: &str, bytes: &[u8]) -> bool {
    match mime {
        "image/png" => bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n",
        "image/jpeg" => bytes.len() >= 3 && &bytes[..3] == b"\xFF\xD8\xFF",
        "image/gif" => bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a"),
        "image/webp" => bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        _ => false,
    }
}

fn ensure_private_dir(path: &Path) -> Result<(), AttachmentError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        if !path.exists() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)
                .map_err(|err| AttachmentError::Io(format!("创建附件目录失败：{err}")))?;
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|err| AttachmentError::Io(format!("设置附件目录权限 0700 失败：{err}")))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)
            .map_err(|err| AttachmentError::Io(format!("创建附件目录失败：{err}")))?;
    }
    Ok(())
}

fn write_private_file_atomic(target_path: &Path, data: &[u8]) -> Result<(), AttachmentError> {
    let parent = target_path
        .parent()
        .ok_or_else(|| AttachmentError::Io("目标文件路径缺少父目录".to_owned()))?;
    let tmp_path = parent.join(format!(".tmp-{}", Uuid::new_v4()));

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(data)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(AttachmentError::Io(format!("写入附件临时文件失败：{err}")));
    }

    if let Err(err) = fs::rename(&tmp_path, target_path) {
        // Windows 上目标文件已存在时 rename 可能失败，回退为替换语义。
        #[cfg(windows)]
        {
            if target_path.exists() {
                let _ = fs::remove_file(target_path);
                if fs::rename(&tmp_path, target_path).is_ok() {
                    return Ok(());
                }
            }
        }
        let _ = fs::remove_file(&tmp_path);
        return Err(AttachmentError::Io(format!("提交附件文件失败：{err}")));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(target_path, fs::Permissions::from_mode(0o600));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\nFAKE_PNG_PAYLOAD";
    const JPEG_BYTES: &[u8] = b"\xFF\xD8\xFF\xE0FAKE_JPEG_PAYLOAD";
    const GIF_BYTES: &[u8] = b"GIF89aFAKE_GIF_PAYLOAD";
    const WEBP_BYTES: &[u8] = b"RIFF\x24\x00\x00\x00WEBPVP8 ";

    #[test]
    fn validates_mime_magic_bytes_size_and_persists_index() {
        let dir = tempdir().expect("tempdir");
        let store = DiskAttachmentStore::open(dir.path()).expect("open");

        let png = store
            .store_upload("image/png; charset=binary", PNG_BYTES)
            .expect("png ok");
        assert_eq!(png.media_type, "image/png");
        let _ = store.store_upload("image/jpeg", JPEG_BYTES).expect("jpg");
        let _ = store.store_upload("image/gif", GIF_BYTES).expect("gif");
        let _ = store.store_upload("image/webp", WEBP_BYTES).expect("webp");

        // 伪造 MIME：纯文本冒充 image/png 必须拒绝。
        assert!(matches!(
            store.store_upload("image/png", b"plain text pretending to be png"),
            Err(AttachmentError::InvalidImage(_))
        ));
        assert!(matches!(
            store.store_upload("text/plain", b"hello"),
            Err(AttachmentError::UnsupportedMediaType(_))
        ));
        assert!(matches!(
            store.store_upload("image/png", b""),
            Err(AttachmentError::EmptyPayload)
        ));

        // 重新打开目录后元数据索引仍完整可用。
        let reopened = DiskAttachmentStore::open(dir.path()).expect("reopen");
        assert!(reopened.get_metadata(&png.id).is_some());
    }

    #[test]
    fn binding_prevents_duplicates_overflow_cross_ticket_access_and_preserves_bound_on_cleanup() {
        let dir = tempdir().expect("tempdir");
        let store = DiskAttachmentStore::open(dir.path()).expect("open");
        let t0 = Utc::now() - Duration::hours(2);
        let t1 = Utc::now();

        let a1 = store
            .store_upload_at("image/png", PNG_BYTES, t0)
            .expect("a1");
        let orphan_expired = store
            .store_upload_at("image/png", PNG_BYTES, t0)
            .expect("orphan old");
        let orphan_fresh = store
            .store_upload_at("image/png", PNG_BYTES, t1)
            .expect("orphan fresh");

        let tk1 = TicketId::new("tk-1").expect("tk1");
        let tk2 = TicketId::new("tk-2").expect("tk2");

        // 拒绝单条消息重复 ID。
        assert!(matches!(
            store.validate_and_bind(&[a1.id.clone(), a1.id.clone()], &tk1),
            Err(AttachmentError::DuplicateAttachmentId(_))
        ));

        // 绑定到 tk1 成功。
        let bound = store
            .validate_and_bind(std::slice::from_ref(&a1.id), &tk1)
            .expect("bind tk1");
        assert_eq!(bound.refs.len(), 1);
        assert_eq!(bound.newly_bound_ids, vec![a1.id.clone()]);

        // 跨工单越权复用必须拒绝。
        assert!(matches!(
            store.validate_and_bind(std::slice::from_ref(&a1.id), &tk2),
            Err(AttachmentError::BoundToAnotherTicket(_))
        ));

        // 孤儿 TTL 清理（1 小时）：只删 orphan_expired，保留已绑定的 a1 和未过期的 orphan_fresh。
        let removed = store
            .cleanup_expired_orphans(Duration::hours(1), t1)
            .expect("cleanup");
        assert_eq!(removed, 1);
        assert!(store.get_metadata(&orphan_expired.id).is_none());
        assert!(store.get_metadata(&a1.id).is_some());
        assert!(store.get_metadata(&orphan_fresh.id).is_some());
    }
}
