//! 人工运维登记。安装凭据只由本机系统凭据库持有。
// 此模块只在 C ABI 登记入口处解引用调用者提供的字符串。
#![allow(unsafe_code)]
use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use remoteops_enrollment::{MAX_SETUP_BYTES, SetupDocument, client};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::ffi::{CStr, CString, c_char};
use uuid::Uuid;
use zeroize::Zeroizing;

#[cfg(any(windows, target_os = "macos"))]
fn entry(key: &str) -> Result<keyring::Entry> {
    const SERVICE: &str = "RemoteOps Human Desktop";
    if key.len() != 43 || URL_SAFE_NO_PAD.decode(key).map_or(true, |v| v.len() != 32) {
        bail!("本机授权引用无效，请重新导入");
    }
    keyring::Entry::store_status()
        .as_ref()
        .map_err(|_| anyhow::anyhow!("系统凭据库不可用"))?;
    #[cfg(windows)]
    {
        let modifiers = std::collections::HashMap::from([("persistence", "Local")]);
        let inner = keyring_core::Entry::new_with_modifiers(SERVICE, key, &modifiers)
            .context("无法打开系统凭据库")?;
        Ok(keyring::Entry { inner })
    }
    #[cfg(target_os = "macos")]
    {
        keyring::Entry::new(SERVICE, key).context("无法打开系统钥匙串")
    }
}

#[cfg(any(windows, target_os = "macos"))]
fn credential(key: &str, create: bool) -> Result<Zeroizing<String>> {
    use rand::{RngCore as _, rngs::OsRng};
    let item = entry(key)?;
    match item.get_password() {
        Ok(value) => Ok(Zeroizing::new(value)),
        Err(keyring::Error::NoEntry) if create => {
            let mut bytes = Zeroizing::new([0_u8; 32]);
            OsRng
                .try_fill_bytes(&mut *bytes)
                .context("无法生成设备凭据")?;
            let value = Zeroizing::new(format!(
                "roh1.{}.{}",
                Uuid::new_v4(),
                URL_SAFE_NO_PAD.encode(*bytes)
            ));
            item.set_password(&value).context("无法保存系统设备凭据")?;
            Ok(value)
        }
        Err(_) => bail!("无法读取本机设备凭据，请检查系统凭据库"),
    }
}
#[cfg(not(any(windows, target_os = "macos")))]
fn credential(_: &str, _: bool) -> Result<Zeroizing<String>> {
    bail!("人工桌面登记需要 Windows 或 macOS 系统凭据库")
}

pub(super) fn token(key: &str) -> Result<String> {
    Ok(credential(key, false)?.to_string())
}

fn process(code: &str, import: bool) -> Result<Value> {
    if code.len() > MAX_SETUP_BYTES {
        bail!("授权串过长");
    }
    let raw = code
        .trim()
        .strip_prefix("remoteops-human-setup-v1.")
        .context("请粘贴中继签发的人工运维授权串")?;
    let bytes = Zeroizing::new(URL_SAFE_NO_PAD.decode(raw).context("授权串编码无效")?);
    let setup: SetupDocument =
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("授权串格式无效"))?;
    setup.validate()?;
    let key = URL_SAFE_NO_PAD.encode(Sha256::digest(&*bytes));
    if !import {
        return Ok(
            json!({"relay": setup.relay, "enrollment_url":setup.enrollment_url, "expires_at":setup.expires_at, "registration_key":key}),
        );
    }
    // 绑定整个授权串，可在响应丢失后重试，也隔离被改写的登记地址。
    let value = credential(&key, true)?;
    let (id, secret) = value
        .strip_prefix("roh1.")
        .and_then(|v| v.split_once('.'))
        .context("设备凭据损坏")?;
    let id = Uuid::parse_str(id).context("设备凭据损坏")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let response = runtime.block_on(client::redeem(&setup, id, secret, true))?;
    client::validate_response(&setup, id, &response)?;
    Ok(
        json!({"relay":response.relay, "server":response.server_name, "owner":response.owner_id,
        "relay_ca_pem":response.relay_ca_pem, "registration_key":key}),
    )
}

/// 预览或兑换人工运维授权串，仅返回公开连接信息或脱敏错误。
/// # Safety
/// code 必须在调用期间指向有效的 NUL 结尾 UTF-8 文本。返回值由 `ro_free_string` 释放。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ro_human_enroll(code: *const c_char, import: bool) -> *mut c_char {
    let result = if code.is_null() {
        Err(anyhow::anyhow!("缺少授权串"))
    } else {
        unsafe { CStr::from_ptr(code) }
            .to_str()
            .context("授权串编码无效")
            .and_then(|s| process(s, import))
    };
    let value = result.unwrap_or_else(|e| json!({"error":e.to_string()}));
    CString::new(value.to_string()).map_or(std::ptr::null_mut(), CString::into_raw)
}
