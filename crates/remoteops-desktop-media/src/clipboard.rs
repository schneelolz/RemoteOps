//! 有效人工桌面租约使用的系统剪贴板（Windows OLE / macOS `NSPasteboard`）。
// Clipboard is an FFI handle whose ownership is released exactly once in Drop.
#![allow(unsafe_code)]

use std::{ffi::c_void, ptr::NonNull};
unsafe extern "C" {
    fn ro_clip_new() -> *mut c_void;
    fn ro_clip_free(raw: *mut c_void);
    fn ro_clip_take(raw: *mut c_void, buf: *mut u8, cap: i32) -> i32;
    fn ro_clip_push(raw: *mut c_void, buf: *const u8, n: i32) -> i32;
}
/// 一个可撤销的双向剪贴板连接。
pub struct Clipboard {
    handle: NonNull<c_void>,
    buffer: Vec<u8>,
}
// 原生入口用互斥锁跨线程排队，所有 OLE 对象留在原生 STA 线程。
unsafe impl Send for Clipboard {}
impl Clipboard {
    /// 建立本次输入租约专用的剪贴板会话，只观察建立后发生的复制。
    #[must_use]
    pub fn open() -> Option<Self> {
        NonNull::new(unsafe { ro_clip_new() }).map(|handle| Self {
            handle,
            buffer: vec![0; 256 * 1024],
        })
    }
    /// 获取下一个本地事件；错误表示工作线程已经停止。
    ///
    /// # Errors
    ///
    /// 当本机剪贴板工作线程不可用或返回异常长度时返回错误。
    pub fn next_packet(&mut self) -> Result<Option<&[u8]>, &'static str> {
        let cap = i32::try_from(self.buffer.len()).map_err(|_| "剪贴板缓冲过大")?;
        let n = unsafe { ro_clip_take(self.handle.as_ptr(), self.buffer.as_mut_ptr(), cap) };
        if n < 0 {
            return Err("本机剪贴板不可用");
        }
        let len = usize::try_from(n).map_err(|_| "本机剪贴板不可用")?;
        if len > self.buffer.len() {
            return Err("本机剪贴板不可用");
        }
        Ok((len > 0).then(|| &self.buffer[..len]))
    }
    /// 接收已通过身份、租约和摘要校验的对端事件。
    pub fn receive(&mut self, packet: &[u8]) -> bool {
        let Ok(len) = i32::try_from(packet.len()) else {
            return false;
        };
        packet.len() <= self.buffer.len()
            && unsafe { ro_clip_push(self.handle.as_ptr(), packet.as_ptr(), len) == 0 }
    }
}
impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe { ro_clip_free(self.handle.as_ptr()) }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    use super::Clipboard;
    use std::time::{Duration, Instant};

    fn poll_until(clip: &mut Clipboard, timeout: Duration) -> Option<Vec<u8>> {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if let Some(bytes) = clip.next_packet().expect("剪贴板通道应保持可用") {
                return Some(bytes.to_vec());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn macos_clipboard_emits_hello_and_rejects_file_pull() {
        let mut clip = Clipboard::open().expect("macOS 剪贴板工作线程应可启动");
        let hello = poll_until(&mut clip, Duration::from_secs(2)).expect("应发出握手包 Hello");
        assert_eq!(hello, vec![6]);

        assert!(clip.receive(&[6]));
        assert!(clip.receive(&[5]));

        // 发送 Pull(offer=1, index=0, offset=0, req=42, length=64)，期望收到 Block(req=42, ok=0)。
        let mut pull = vec![3_u8];
        pull.extend_from_slice(&1_u64.to_le_bytes());
        pull.extend_from_slice(&0_u32.to_le_bytes());
        pull.extend_from_slice(&0_u64.to_le_bytes());
        pull.extend_from_slice(&42_u64.to_le_bytes());
        pull.extend_from_slice(&64_u32.to_le_bytes());
        assert!(clip.receive(&pull));

        let reply = poll_until(&mut clip, Duration::from_secs(2)).expect("应回复 Block 拒绝包");
        let mut expected = vec![4_u8];
        expected.extend_from_slice(&42_u64.to_le_bytes());
        expected.push(0);
        assert_eq!(reply, expected);
    }
}
