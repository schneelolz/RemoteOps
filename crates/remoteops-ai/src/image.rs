//! 多模态图片输入类型、前置校验与安全日志展示。

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use serde::{Deserialize, Serialize};

use crate::AiError;

/// 单张图片允许的最大原始字节数（10 MiB）。
pub const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;

/// 单次请求（包含历史轮次与当前轮）允许携带的最大图片张数。
pub const MAX_IMAGES_PER_REQUEST: usize = 5;

/// 支持的安全图片 MIME 类型白名单。
pub const SUPPORTED_IMAGE_MIME_TYPES: [&str; 4] =
    ["image/png", "image/jpeg", "image/webp", "image/gif"];

/// 单张图片在标准 Base64 编码下的最大允许字符长度。
const MAX_BASE64_LEN: usize = MAX_IMAGE_BYTES.div_ceil(3) * 4;

/// 模型分析图片时的清晰度档位。
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageDetail {
    /// 由服务端自动选择清晰度（默认）。
    #[default]
    Auto,
    /// 低清晰度档位。
    Low,
    /// 高清晰度档位。
    High,
}

impl ImageDetail {
    /// 返回协议字段使用的清晰度字符串值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Low => "low",
            Self::High => "high",
        }
    }
}

/// 经过前置校验的多模态图片输入。
#[derive(Clone, Eq, PartialEq)]
pub struct ImageInput {
    // 规范化后的安全图片 MIME 类型。
    media_type: String,
    // 规范化后的标准 Base64 内容。
    base64_data: String,
    // 原始图片字节数，用于安全摘要输出与体积审计。
    byte_len: usize,
    // 期望模型使用的清晰度档位。
    detail: ImageDetail,
}

impl ImageInput {
    /// 从原始图片字节构造图片输入，并自动进行 Base64 编码与前置校验。
    pub fn from_bytes(media_type: impl AsRef<str>, bytes: &[u8]) -> Result<Self, AiError> {
        let normalized_mime = normalize_media_type(media_type.as_ref())?;
        validate_byte_len(bytes.len())?;
        Ok(Self {
            media_type: normalized_mime,
            base64_data: BASE64_STANDARD.encode(bytes),
            byte_len: bytes.len(),
            detail: ImageDetail::Auto,
        })
    }

    /// 从已编码的 Base64 字符串与 MIME 类型构造图片输入，并执行格式与体积校验。
    pub fn from_base64(
        media_type: impl AsRef<str>,
        base64_data: impl AsRef<str>,
    ) -> Result<Self, AiError> {
        let normalized_mime = normalize_media_type(media_type.as_ref())?;
        let trimmed = base64_data.as_ref().trim();
        if trimmed.is_empty() {
            return Err(AiError::Configuration(
                "图片 Base64 数据不能为空".to_owned(),
            ));
        }
        if trimmed.len() > MAX_BASE64_LEN {
            return Err(AiError::Configuration(format!(
                "单张图片不能超过 {MAX_IMAGE_BYTES} 字节"
            )));
        }
        let decoded = BASE64_STANDARD
            .decode(trimmed)
            .map_err(|_| AiError::Configuration("图片 Base64 编码格式无效".to_owned()))?;
        validate_byte_len(decoded.len())?;
        Ok(Self {
            media_type: normalized_mime,
            base64_data: trimmed.to_owned(),
            byte_len: decoded.len(),
            detail: ImageDetail::Auto,
        })
    }

    /// 指定图片清晰度档位。
    #[must_use]
    pub const fn with_detail(mut self, detail: ImageDetail) -> Self {
        self.detail = detail;
        self
    }

    /// 返回规范化后的图片 MIME 类型。
    #[must_use]
    pub fn media_type(&self) -> &str {
        &self.media_type
    }

    /// 返回已编码的标准 Base64 字符串。
    #[must_use]
    pub fn base64_data(&self) -> &str {
        &self.base64_data
    }

    /// 返回原始图片字节长度。
    #[must_use]
    pub const fn byte_len(&self) -> usize {
        self.byte_len
    }

    /// 返回图片清晰度档位。
    #[must_use]
    pub const fn detail(&self) -> ImageDetail {
        self.detail
    }

    /// 生成标准 `data:<media_type>;base64,<data>` URL。
    #[must_use]
    pub fn to_data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type, self.base64_data)
    }
}

impl std::fmt::Debug for ImageInput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ImageInput")
            .field("media_type", &self.media_type)
            .field("byte_len", &self.byte_len)
            .field("detail", &self.detail)
            .finish_non_exhaustive()
    }
}

/// 校验单次请求携带的总图片张数是否超过上限。
pub(crate) fn validate_image_count(total_images: usize) -> Result<(), AiError> {
    if total_images > MAX_IMAGES_PER_REQUEST {
        return Err(AiError::Configuration(format!(
            "单次请求最多支持 {MAX_IMAGES_PER_REQUEST} 张图片，当前包含 {total_images} 张"
        )));
    }
    Ok(())
}

fn normalize_media_type(media_type: &str) -> Result<String, AiError> {
    let normalized = media_type.trim().to_ascii_lowercase();
    if SUPPORTED_IMAGE_MIME_TYPES.contains(&normalized.as_str()) {
        Ok(normalized)
    } else {
        Err(AiError::Configuration(format!(
            "不支持的图片类型（仅允许 {}）",
            SUPPORTED_IMAGE_MIME_TYPES.join("、")
        )))
    }
}

fn validate_byte_len(byte_len: usize) -> Result<(), AiError> {
    if byte_len == 0 {
        return Err(AiError::Configuration("图片内容不能为空".to_owned()));
    }
    if byte_len > MAX_IMAGE_BYTES {
        return Err(AiError::Configuration(format!(
            "单张图片大小 {byte_len} 字节超过上限 {MAX_IMAGE_BYTES} 字节"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_bytes_builds_data_url_and_normalizes_mime() {
        let image = ImageInput::from_bytes(" IMAGE/PNG ", &[0x89, 0x50, 0x4E, 0x47])
            .expect("合法 PNG 字节应构造成功")
            .with_detail(ImageDetail::High);
        assert_eq!(image.media_type(), "image/png");
        assert_eq!(image.byte_len(), 4);
        assert_eq!(image.detail(), ImageDetail::High);
        assert_eq!(image.base64_data(), "iVBORw==");
        assert_eq!(image.to_data_url(), "data:image/png;base64,iVBORw==");
    }

    #[test]
    fn from_base64_accepts_all_supported_mimes() {
        for mime in SUPPORTED_IMAGE_MIME_TYPES {
            let image =
                ImageInput::from_base64(mime, "  AQIDBA==  ").expect("白名单内 MIME 应构造成功");
            assert_eq!(image.media_type(), mime);
            assert_eq!(image.byte_len(), 4);
            assert_eq!(image.detail(), ImageDetail::Auto);
            assert_eq!(image.to_data_url(), format!("data:{mime};base64,AQIDBA=="));
        }
    }

    #[test]
    fn rejects_unsupported_mime_empty_invalid_base64_and_oversize() {
        let err = ImageInput::from_bytes("image/svg+xml", b"<svg/>").expect_err("SVG 必须被拒绝");
        assert!(matches!(err, AiError::Configuration(_)));

        let err = ImageInput::from_bytes("image/png", &[]).expect_err("空字节必须被拒绝");
        assert!(matches!(err, AiError::Configuration(_)));

        let err = ImageInput::from_base64("image/jpeg", "   ").expect_err("空 Base64 必须被拒绝");
        assert!(matches!(err, AiError::Configuration(_)));

        let secret_bad_b64 = "NOT_VALID_BASE64_SECRET_PAYLOAD!!!";
        let err = ImageInput::from_base64("image/webp", secret_bad_b64)
            .expect_err("非法 Base64 必须被拒绝");
        assert!(matches!(err, AiError::Configuration(_)));
        assert!(!err.to_string().contains(secret_bad_b64));

        let oversize = vec![0xAB; MAX_IMAGE_BYTES + 1];
        let err = ImageInput::from_bytes("image/gif", &oversize)
            .expect_err("超过 10 MiB 原始字节必须被拒绝");
        assert!(matches!(err, AiError::Configuration(_)));

        let oversize_b64 = BASE64_STANDARD.encode(&oversize);
        let err = ImageInput::from_base64("image/gif", &oversize_b64)
            .expect_err("超过 10 MiB 的 Base64 必须被拒绝");
        assert!(matches!(err, AiError::Configuration(_)));

        let exact_max = vec![0x42; MAX_IMAGE_BYTES];
        let exact_img =
            ImageInput::from_bytes("image/png", &exact_max).expect("恰好 10 MiB 应允许构造");
        assert_eq!(exact_img.byte_len(), MAX_IMAGE_BYTES);
    }

    #[test]
    fn debug_output_never_leaks_base64_content() {
        let image = ImageInput::from_bytes("image/jpeg", b"sensitive-image-payload-bytes")
            .expect("合法图片应构造成功")
            .with_detail(ImageDetail::Low);
        let debug = format!("{image:?}");
        assert!(!debug.contains(image.base64_data()));
        assert!(debug.contains("image/jpeg"));
        assert!(debug.contains("byte_len: 29"));
        assert!(debug.contains("Low"));
    }

    #[test]
    fn validate_image_count_enforces_limit() {
        assert!(validate_image_count(0).is_ok());
        assert!(validate_image_count(MAX_IMAGES_PER_REQUEST).is_ok());
        let err = validate_image_count(MAX_IMAGES_PER_REQUEST + 1)
            .expect_err("超过最大图片张数必须返回配置错误");
        assert!(matches!(err, AiError::Configuration(_)));
    }
}
