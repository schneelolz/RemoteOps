//! Windows 原生标题栏亮暗与配色同步辅助（方案 A+）；仅设置 DWM 窗口属性，失败时静默回退。

/// 将原生窗口标题栏同步为指定底色、文字色与亮暗模式。
///
/// Windows 11 上调用 `DwmSetWindowAttribute` 同步 `DWMWA_USE_IMMERSIVE_DARK_MODE`、
/// `DWMWA_CAPTION_COLOR` 与 `DWMWA_TEXT_COLOR`：暗亮模式必须成功，且标题栏底色与文字色均须成功或
/// 返回 `E_INVALIDARG`（Win10 不支持时静默回退方案 A）才返回 `true`；Win11 局部暂态失败或句柄无效
/// 返回 `false` 以便调用方重试。非 Windows 平台返回 `true` 以避免每帧重复调用。
#[must_use]
pub fn apply_window_caption_color(
    hwnd: isize,
    caption_rgb: [u8; 3],
    text_rgb: [u8; 3],
    dark: bool,
) -> bool {
    #[cfg(windows)]
    {
        windows::apply_window_caption_color(hwnd, caption_rgb, text_rgb, dark)
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd, caption_rgb, text_rgb, dark);
        true
    }
}

/// 将 `[R, G, B]` 编码为 Win32 `COLORREF` (`0x00BBGGRR`)。
#[cfg(any(windows, test))]
const fn colorref([r, g, b]: [u8; 3]) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

#[cfg(windows)]
mod windows {
    use super::colorref;
    use std::ptr::null_mut;
    use windows_sys::Win32::{
        Foundation::HWND,
        Graphics::Dwm::{
            DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
            DwmSetWindowAttribute,
        },
        UI::WindowsAndMessaging::{
            IsWindow, IsWindowVisible, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
            SWP_NOZORDER, SetWindowPos,
        },
    };

    // Windows 10 1903/1909 使用的旧版暗色标题栏属性编号。
    const DWMWA_USE_IMMERSIVE_DARK_MODE_BEFORE_20H1: u32 = 19;
    // Windows 10 对 Win11 专属标题栏底色/文字色属性返回 E_INVALIDARG，应视为不支持而非暂态失败。
    const HRESULT_E_INVALIDARG: i32 = -2_147_024_809;
    // Win32 BOOL/COLORREF 固定为 4 字节，避免无意义整数截断转换。
    const DWORD_BYTES: u32 = 4;
    const _: () = assert!(std::mem::size_of::<i32>() == 4 && std::mem::size_of::<u32>() == 4);

    // 区分“成功/Win10 不支持（静默回退方案 A）”与“Win11 局部暂态失败（需重试）”。
    pub(super) const fn caption_attr_ok_or_unsupported(hr: i32) -> bool {
        hr == 0 || hr == HRESULT_E_INVALIDARG
    }

    // 安全边界：先验证句柄非空且属于有效窗口，再向系统传递只读栈上 4 字节标量，不转移任何句柄所有权。
    #[allow(unsafe_code)]
    pub(super) fn apply_window_caption_color(
        hwnd: isize,
        caption_rgb: [u8; 3],
        text_rgb: [u8; 3],
        dark: bool,
    ) -> bool {
        if hwnd == 0 {
            return false;
        }
        let hwnd: HWND = hwnd as *mut std::ffi::c_void;
        if unsafe { IsWindow(hwnd) } == 0 {
            return false;
        }
        let dark_mode = i32::from(dark);
        let caption = colorref(caption_rgb);
        let text = colorref(text_rgb);
        unsafe {
            let dark_hr = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE.cast_unsigned(),
                (&raw const dark_mode).cast(),
                DWORD_BYTES,
            );
            let dark_applied = dark_hr == 0
                || DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_USE_IMMERSIVE_DARK_MODE_BEFORE_20H1,
                    (&raw const dark_mode).cast(),
                    DWORD_BYTES,
                ) == 0;
            // Win11 22000+ 支持自定义标题栏底色与文字色；Win10 返回 E_INVALIDARG 时静默回退方案 A。
            let caption_hr = DwmSetWindowAttribute(
                hwnd,
                DWMWA_CAPTION_COLOR.cast_unsigned(),
                (&raw const caption).cast(),
                DWORD_BYTES,
            );
            let text_hr = DwmSetWindowAttribute(
                hwnd,
                DWMWA_TEXT_COLOR.cast_unsigned(),
                (&raw const text).cast(),
                DWORD_BYTES,
            );
            let any_applied = dark_applied || caption_hr == 0 || text_hr == 0;
            if any_applied && IsWindowVisible(hwnd) != 0 {
                let _ = SetWindowPos(
                    hwnd,
                    null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
            dark_applied
                && caption_attr_ok_or_unsupported(caption_hr)
                && caption_attr_ok_or_unsupported(text_hr)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colorref_encodes_rgb_in_win32_bgr_order() {
        assert_eq!(colorref([0xF4, 0xF5, 0xF7]), 0x00F7_F5F4);
        assert_eq!(colorref([0x0F, 0x11, 0x15]), 0x0015_110F);
        assert_eq!(colorref([0x25, 0x63, 0xEB]), 0x00EB_6325);
    }

    #[test]
    fn null_window_handle_is_safely_ignored() {
        let light = apply_window_caption_color(0, [244, 245, 247], [14, 23, 38], false);
        let dark = apply_window_caption_color(0, [15, 17, 21], [232, 235, 240], true);
        if cfg!(windows) {
            assert!(!light);
            assert!(!dark);
            assert!(!apply_window_caption_color(
                1,
                [15, 17, 21],
                [232, 235, 240],
                true
            ));
        } else {
            assert!(light);
            assert!(dark);
        }
    }

    #[cfg(windows)]
    #[test]
    fn caption_attr_helper_distinguishes_win10_unsupported_from_transient_failure() {
        assert!(windows::caption_attr_ok_or_unsupported(0));
        assert!(windows::caption_attr_ok_or_unsupported(-2_147_024_809));
        // E_FAIL / E_HANDLE 等暂态错误不得被当作成功缓存。
        assert!(!windows::caption_attr_ok_or_unsupported(-2_147_467_259));
        assert!(!windows::caption_attr_ok_or_unsupported(-2_147_024_890));
    }
}
