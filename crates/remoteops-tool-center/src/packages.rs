use std::{
    collections::HashMap,
    fs::File,
    io::{Read as _, Write as _},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use url::Url;

use crate::{
    MAX_PACKAGE_SIZE, PACKAGE_CHUNK_SIZE, PackageReceipt, PackageSource, Result, error, storage,
    valid_sha,
};

pub(crate) struct Upload {
    pub actor: String,
    pub archive: tempfile::NamedTempFile,
    pub size: u64,
    pub sha256: String,
    pub offset: u64,
    pub updated: Instant,
}

pub(crate) fn expire(uploads: &mut HashMap<String, Upload>) {
    uploads.retain(|_, upload| upload.updated.elapsed() < Duration::from_mins(15));
}

pub(crate) fn begin(
    root: &Path,
    actor: &str,
    size: u64,
    sha256: &str,
    uploads: &mut HashMap<String, Upload>,
) -> Result<String> {
    expire(uploads);
    if size == 0 || size > MAX_PACKAGE_SIZE || !valid_sha(sha256) {
        return Err(error("invalid_package_identity", "包大小或 SHA-256 无效"));
    }
    if uploads.len() >= 8 || uploads.values().filter(|u| u.actor == actor).count() >= 2 {
        return Err(error("upload_limit", "并行上传数量超过限制"));
    }
    let id = uuid::Uuid::new_v4().to_string();
    uploads.insert(
        id.clone(),
        Upload {
            actor: actor.into(),
            archive: tempfile::NamedTempFile::new_in(root).map_err(storage)?,
            size,
            sha256: sha256.into(),
            offset: 0,
            updated: Instant::now(),
        },
    );
    Ok(id)
}

pub(crate) fn chunk(upload: &mut Upload, actor: &str, offset: u64, encoded: &str) -> Result<u64> {
    if upload.actor != actor {
        return Err(error("upload_not_found", "上传不存在或不属于当前操作者"));
    }
    if encoded.len() > PACKAGE_CHUNK_SIZE.div_ceil(3) * 4 {
        return Err(error("chunk_limit", "分块超过 256 KiB"));
    }
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|_| error("invalid_chunk", "分块编码无效"))?;
    if bytes.len() > PACKAGE_CHUNK_SIZE {
        return Err(error("chunk_limit", "分块超过 256 KiB"));
    }
    if bytes.is_empty() || offset != upload.offset || offset + bytes.len() as u64 > upload.size {
        return Err(error("invalid_chunk", "分块偏移或长度无效"));
    }
    upload.archive.write_all(&bytes).map_err(storage)?;
    upload.offset += bytes.len() as u64;
    upload.updated = Instant::now();
    Ok(upload.offset)
}

pub(crate) fn hash_archive(path: &Path) -> Result<(u64, String)> {
    let metadata = std::fs::symlink_metadata(path).map_err(storage)?;
    if !metadata.is_file()
        || metadata.file_type().is_symlink()
        || metadata.len() == 0
        || metadata.len() > MAX_PACKAGE_SIZE
    {
        return Err(error("invalid_package", "ZIP 文件无效或大小超过限制"));
    }
    let mut file = File::open(path).map_err(storage)?;
    let mut hash = Sha256::new();
    let mut bytes = vec![0_u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        let read = file.read(&mut bytes).map_err(storage)?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total > MAX_PACKAGE_SIZE {
            return Err(error("package_limit", "ZIP 文件超过 1 GiB"));
        }
        hash.update(&bytes[..read]);
    }
    Ok((total, format!("{:x}", hash.finalize())))
}

pub(crate) async fn validate(path: PathBuf, scratch_root: PathBuf) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        remoteops_resources::validate_archive_in(&path, &scratch_root)
            .map_err(|e| error(&e.code, &e.message))
    })
    .await
    .map_err(|_| error("package_worker_failed", "包校验工作线程失败"))?
}

pub(crate) async fn finish(
    mut upload: Upload,
    packages_root: &Path,
    scratch_root: &Path,
) -> Result<PackageReceipt> {
    if upload.offset != upload.size {
        return Err(error("incomplete_upload", "上传尚未完成"));
    }
    upload.archive.flush().map_err(storage)?;
    let archive_path = upload.archive.path().to_path_buf();
    let (size, sha256) = tokio::task::spawn_blocking(move || hash_archive(&archive_path))
        .await
        .map_err(|_| error("package_worker_failed", "包摘要工作线程失败"))??;
    if size != upload.size || sha256 != upload.sha256 {
        return Err(error("hash_mismatch", "上传包的大小或 SHA-256 不符"));
    }
    validate(
        upload.archive.path().to_path_buf(),
        scratch_root.to_path_buf(),
    )
    .await?;
    let target = packages_root.join(format!("{sha256}.zip"));
    if let Err(persist) = upload.archive.persist_noclobber(&target) {
        if !target.exists() {
            return Err(storage(persist.error));
        }
        let existing = target.clone();
        let actual = tokio::task::spawn_blocking(move || hash_archive(&existing))
            .await
            .map_err(|_| error("package_worker_failed", "包摘要工作线程失败"))??;
        if actual != (size, sha256.clone()) {
            return Err(error("package_corrupt", "已有同摘要包内容损坏"));
        }
    }
    Ok(PackageReceipt {
        size,
        sha256,
        file_verified: true,
        source: PackageSource::Hosted,
    })
}

pub(crate) fn external_url(value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|_| error("invalid_external_url", "外部包 URL 无效"))?;
    if value.len() > 16 * 1024
        || url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(error(
            "invalid_external_url",
            "仅允许无用户信息的 HTTPS 包地址",
        ));
    }
    Ok(url)
}

pub(crate) async fn import_external(
    root: &Path,
    value: &str,
    expected: Option<&str>,
) -> Result<PackageReceipt> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let url = external_url(value)?;
    let addresses = resolve_external_host(&url).await?;
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_mins(10));
    if let Some(url::Host::Domain(domain)) = url.host() {
        builder = builder.resolve_to_addrs(domain, &addresses);
    }
    let client = builder
        .build()
        .map_err(|_| error("external_download_failed", "无法创建外链下载客户端"))?;
    import_external_with_client(root, value, expected, &client).await
}

pub(crate) async fn import_external_with_client(
    root: &Path,
    value: &str,
    expected: Option<&str>,
    client: &reqwest::Client,
) -> Result<PackageReceipt> {
    let url = external_url(value)?;
    // 该入口接收调用方提供的 Client，可能已通过 resolve 固定到测试或受控连接器。
    // 对字面 IP（含 IPv6）仍在发起请求前拒绝危险地址，生产入口 `import_external` 会额外执行 DNS 校验并固定解析结果。
    if let Some(address) = literal_host_ip(&url)
        && is_blocked_external_ip(address)
    {
        return Err(error(
            "invalid_external_url",
            "外部包地址解析到受禁止的内网或保留地址",
        ));
    }
    if expected.is_some_and(|sha| !valid_sha(sha)) {
        return Err(error("invalid_package_identity", "包 SHA-256 无效"));
    }
    // 禁止重定向，避免签名参数跨来源泄露；过期地址返回固定脱敏错误。
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|_| error("external_download_failed", "外部 ZIP 请求失败"))?;
    if !response.status().is_success() {
        return Err(error(
            "external_http_status",
            "外部 ZIP 地址已过期或返回非成功状态",
        ));
    }
    if response
        .content_length()
        .is_some_and(|size| size == 0 || size > MAX_PACKAGE_SIZE)
    {
        return Err(error("package_limit", "外部 ZIP 大小超过限制"));
    }
    let archive = tempfile::NamedTempFile::new_in(root).map_err(storage)?;
    let mut output = tokio::fs::File::from_std(archive.reopen().map_err(storage)?);
    let mut size = 0_u64;
    let mut hash = Sha256::new();
    while let Some(bytes) = response
        .chunk()
        .await
        .map_err(|_| error("external_download_failed", "读取外部 ZIP 失败"))?
    {
        size += bytes.len() as u64;
        if size > MAX_PACKAGE_SIZE {
            return Err(error("package_limit", "外部 ZIP 超过 1 GiB"));
        }
        hash.update(&bytes);
        output.write_all(&bytes).await.map_err(storage)?;
    }
    output.flush().await.map_err(storage)?;
    drop(output);
    let sha256 = format!("{:x}", hash.finalize());
    if size == 0 || expected.is_some_and(|expected| expected != sha256) {
        return Err(error("hash_mismatch", "外部 ZIP 的大小或 SHA-256 不符"));
    }
    validate(archive.path().to_path_buf(), root.to_path_buf()).await?;
    Ok(PackageReceipt {
        size,
        sha256,
        file_verified: true,
        source: PackageSource::External { url: value.into() },
    })
}

fn literal_host_ip(url: &Url) -> Option<IpAddr> {
    match url.host()? {
        url::Host::Ipv4(address) => Some(IpAddr::V4(address)),
        url::Host::Ipv6(address) => Some(IpAddr::V6(address)),
        url::Host::Domain(_) => None,
    }
}

async fn resolve_external_host(url: &Url) -> Result<Vec<SocketAddr>> {
    let port = url.port_or_known_default().unwrap_or(443);
    let addresses = match url.host() {
        Some(url::Host::Ipv4(address)) => vec![SocketAddr::new(IpAddr::V4(address), port)],
        Some(url::Host::Ipv6(address)) => vec![SocketAddr::new(IpAddr::V6(address), port)],
        Some(url::Host::Domain(domain)) => tokio::net::lookup_host((domain, port))
            .await
            .map_err(|_| error("invalid_external_url", "外部包地址无法解析"))?
            .collect(),
        None => {
            return Err(error("invalid_external_url", "外部包 URL 缺少主机名"));
        }
    };
    if addresses.is_empty()
        || addresses
            .iter()
            .any(|address| is_blocked_external_ip(address.ip()))
    {
        return Err(error(
            "invalid_external_url",
            "外部包地址解析到受禁止的内网或保留地址",
        ));
    }
    Ok(addresses)
}

pub(crate) fn is_blocked_external_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            address.is_private()
                || address.is_loopback()
                || address.is_link_local()
                || address.is_unspecified()
                || address.is_broadcast()
                || address.is_multicast()
                || is_ipv4_in_range(address, [0, 0, 0, 0], [0, 255, 255, 255])
                || is_ipv4_in_range(address, [100, 64, 0, 0], [100, 127, 255, 255])
                || is_ipv4_in_range(address, [192, 0, 0, 0], [192, 0, 0, 255])
                || is_ipv4_in_range(address, [192, 0, 2, 0], [192, 0, 2, 255])
                || is_ipv4_in_range(address, [192, 88, 99, 0], [192, 88, 99, 255])
                || is_ipv4_in_range(address, [198, 18, 0, 0], [198, 19, 255, 255])
                || is_ipv4_in_range(address, [198, 51, 100, 0], [198, 51, 100, 255])
                || is_ipv4_in_range(address, [203, 0, 113, 0], [203, 0, 113, 255])
                || is_ipv4_in_range(address, [240, 0, 0, 0], [255, 255, 255, 255])
        }
        IpAddr::V6(address) => {
            if let Some(mapped) = address.to_ipv4_mapped() {
                return is_blocked_external_ip(IpAddr::V4(mapped));
            }
            let segments = address.segments();
            // 仅放行全球单播 2000::/3，其余保留与过渡段（含 ::/96、::ffff:0:0:0/96、
            // NAT64 64:ff9b::/96 与 64:ff9b:1::/48、丢弃段 100::/64、ULA fc00::/7、
            // 链路本地 fe80::/10、Site-Local fec0::/10、组播 ff00::/8）全部拦截。
            let is_global_unicast = (segments[0] & 0xe000) == 0x2000;
            if !is_global_unicast {
                return true;
            }
            // 在 2000::/3 内继续排除 Teredo、基准测试、ORCHID/ORCHIDv2、文档段和 6to4。
            (segments[0] == 0x2001
                && (segments[1] == 0
                    || (segments[1] == 0x0002 && segments[2] == 0)
                    || (segments[1] & 0xfff0) == 0x0010
                    || (segments[1] & 0xfff0) == 0x0020
                    || segments[1] == 0x0db8))
                || segments[0] == 0x2002
                || (segments[0] == 0x3fff && (segments[1] & 0xf000) == 0)
        }
    }
}

fn is_ipv4_in_range(address: Ipv4Addr, start: [u8; 4], end: [u8; 4]) -> bool {
    let value = u32::from(address);
    value >= u32::from(Ipv4Addr::from(start)) && value <= u32::from(Ipv4Addr::from(end))
}
