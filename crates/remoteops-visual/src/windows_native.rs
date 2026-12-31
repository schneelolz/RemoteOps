//! 原生常驻 Win32 / COM UIA / WIC 图形工作线程（零 PowerShell 冷启动）。
#![allow(unsafe_code)]

use std::ffi::{CString, c_char, c_int, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::VisualProviderError;

type Sha256HexFn = extern "C" fn(*const u8, usize, *mut c_char);
type BufferAllocFn = extern "C" fn(*mut c_void, *const u8, usize);

unsafe extern "C" {
    fn ro_visual_engine_new(
        hash_fn: Sha256HexFn,
        err_cb: BufferAllocFn,
        err_ctx: *mut c_void,
    ) -> *mut c_void;
    fn ro_visual_engine_free(handle: *mut c_void);

    fn ro_visual_observe(
        handle: *mut c_void,
        include_screenshot: c_int,
        include_ui_tree: c_int,
        display_id_utf8: *const c_char,
        crossdesk_dll_path: *const u16,
        json_cb: BufferAllocFn,
        json_ctx: *mut c_void,
        png_cb: BufferAllocFn,
        png_ctx: *mut c_void,
        err_cb: BufferAllocFn,
        err_ctx: *mut c_void,
    ) -> c_int;

    fn ro_visual_focus_window(
        handle: *mut c_void,
        window_fp_utf8: *const c_char,
        json_cb: BufferAllocFn,
        json_ctx: *mut c_void,
        err_cb: BufferAllocFn,
        err_ctx: *mut c_void,
    ) -> c_int;

    fn ro_visual_invoke(
        handle: *mut c_void,
        window_fp_utf8: *const c_char,
        auto_id_utf8: *const c_char,
        name_utf8: *const c_char,
        control_type_utf8: *const c_char,
        target_fp_utf8: *const c_char,
        action_utf8: *const c_char,
        crossdesk_dll_path: *const u16,
        pattern_cb: BufferAllocFn,
        pattern_ctx: *mut c_void,
        err_cb: BufferAllocFn,
        err_ctx: *mut c_void,
    ) -> c_int;

    fn ro_visual_type_text(
        handle: *mut c_void,
        window_fp_utf8: *const c_char,
        auto_id_utf8: *const c_char,
        name_utf8: *const c_char,
        control_type_utf8: *const c_char,
        target_fp_utf8: *const c_char,
        text_utf8: *const c_char,
        crossdesk_dll_path: *const u16,
        method_cb: BufferAllocFn,
        method_ctx: *mut c_void,
        err_cb: BufferAllocFn,
        err_ctx: *mut c_void,
    ) -> c_int;

    fn ro_visual_send_input(
        handle: *mut c_void,
        window_fp_utf8: *const c_char,
        input_utf8: *const c_char,
        x: c_int,
        y: c_int,
        has_end: c_int,
        end_x: c_int,
        end_y: c_int,
        crossdesk_dll_path: *const u16,
        err_cb: BufferAllocFn,
        err_ctx: *mut c_void,
    ) -> c_int;

    #[cfg(test)]
    fn ro_visual_selftest_dpi() -> u32;
    #[cfg(test)]
    fn ro_visual_selftest_input_size() -> usize;
    #[cfg(test)]
    fn ro_visual_selftest_guithreadinfo_size() -> usize;
    #[cfg(test)]
    fn ro_visual_selftest_rejects_control_char() -> c_int;
}

extern "C" fn rust_sha256_hex(data: *const u8, len: usize, out_hex65: *mut c_char) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    if out_hex65.is_null() {
        return;
    }
    let slice = if data.is_null() || len == 0 {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(data, len) }
    };
    let digest = Sha256::digest(slice);
    let mut buf = [0u8; 65];
    for (index, byte) in digest.iter().enumerate() {
        buf[index * 2] = HEX[usize::from(byte >> 4)];
        buf[index * 2 + 1] = HEX[usize::from(byte & 0x0F)];
    }
    unsafe {
        std::ptr::copy_nonoverlapping(buf.as_ptr().cast::<c_char>(), out_hex65, 65);
    }
}

extern "C" fn collect_bytes(ctx: *mut c_void, data: *const u8, len: usize) {
    if ctx.is_null() || data.is_null() || len == 0 {
        return;
    }
    let target = unsafe { &mut *ctx.cast::<Vec<u8>>() };
    let slice = unsafe { std::slice::from_raw_parts(data, len) };
    target.extend_from_slice(slice);
}

fn to_cstring(value: &str) -> Result<CString, VisualProviderError> {
    CString::new(value).map_err(|_| VisualProviderError::Rejected("图形参数包含非法空字节".into()))
}

fn wide_path(path: Option<&PathBuf>) -> Option<Vec<u16>> {
    path.map(|p| p.as_os_str().encode_wide().chain([0]).collect())
}

fn bytes_to_string(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}

/// 在编译期过滤空串与非法摘要，杜绝 PowerShell 空环境变量误启 `CrossDesk` 强校验分支。
pub(crate) const fn parse_crossdesk_sha256(raw: Option<&'static str>) -> Option<&'static str> {
    let Some(text) = raw else {
        return None;
    };
    let bytes = text.as_bytes();
    let mut start = 0;
    let mut end = bytes.len();
    while start < end && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    if end - start != 64 {
        return None;
    }
    let mut i = start;
    while i < end {
        if !bytes[i].is_ascii_hexdigit() {
            return None;
        }
        i += 1;
    }
    Some(text)
}

const PINNED_CROSSDESK_CAPTURE_SHA256: Option<&'static str> =
    parse_crossdesk_sha256(option_env!("REMOTEOPS_CROSSDESK_CAPTURE_SHA256"));

/// 仅当构建期嵌入合法 64 位 SHA-256 时校验并锁定同级 `CrossDesk` 现场组件。
fn open_validated_crossdesk_dll() -> Result<Option<(PathBuf, std::fs::File)>, VisualProviderError> {
    use std::os::windows::fs::OpenOptionsExt;
    let Some(expected) = PINNED_CROSSDESK_CAPTURE_SHA256 else {
        return Ok(None);
    };
    let expected = expected.trim();
    let path = std::env::current_exe()
        .map_err(|error| VisualProviderError::Protocol(error.to_string()))?
        .with_file_name("remoteops-crossdesk-native.dll");
    let mut image = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)
        .map_err(|_| VisualProviderError::Protocol("定制包缺少 CrossDesk 现场组件".into()))?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut image, &mut hasher)
        .map_err(|error| VisualProviderError::Protocol(error.to_string()))?;
    if !expected.eq_ignore_ascii_case(&format!("{:x}", hasher.finalize())) {
        return Err(VisualProviderError::Rejected(
            "CrossDesk 现场组件摘要不一致".into(),
        ));
    }
    Ok(Some((path, image)))
}

pub(crate) struct NativeObserveOutput {
    pub json: Vec<u8>,
    pub png: Vec<u8>,
}

enum WorkerCommand {
    Observe {
        include_screenshot: bool,
        include_ui_tree: bool,
        display_id: String,
        crossdesk_path: Option<PathBuf>,
        _crossdesk_lock: Option<std::fs::File>,
        reply: tokio::sync::oneshot::Sender<Result<NativeObserveOutput, VisualProviderError>>,
    },
    FocusWindow {
        window_fingerprint: String,
        reply: tokio::sync::oneshot::Sender<Result<Vec<u8>, VisualProviderError>>,
    },
    Invoke {
        window_fingerprint: String,
        automation_id: String,
        name: String,
        control_type: String,
        target_fingerprint: String,
        action: String,
        crossdesk_path: Option<PathBuf>,
        _crossdesk_lock: Option<std::fs::File>,
        reply: tokio::sync::oneshot::Sender<Result<String, VisualProviderError>>,
    },
    TypeText {
        window_fingerprint: String,
        automation_id: String,
        name: String,
        control_type: String,
        target_fingerprint: String,
        text: String,
        crossdesk_path: Option<PathBuf>,
        _crossdesk_lock: Option<std::fs::File>,
        reply: tokio::sync::oneshot::Sender<Result<String, VisualProviderError>>,
    },
    SendInput {
        window_fingerprint: String,
        input: String,
        x: i32,
        y: i32,
        end: Option<(i32, i32)>,
        crossdesk_path: Option<PathBuf>,
        _crossdesk_lock: Option<std::fs::File>,
        reply: tokio::sync::oneshot::Sender<Result<(), VisualProviderError>>,
    },
    Shutdown,
}

struct WorkerHandle {
    sender: mpsc::SyncSender<WorkerCommand>,
    thread: Option<JoinHandle<()>>,
}

impl WorkerHandle {
    #[allow(clippy::too_many_lines)]
    fn spawn() -> Result<Self, VisualProviderError> {
        let (sender, receiver) = mpsc::sync_channel::<WorkerCommand>(16);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let thread = std::thread::Builder::new()
            .name("remoteops-visual-sta".to_owned())
            .spawn(move || {
                let mut err_bytes = Vec::new();
                let engine = unsafe {
                    ro_visual_engine_new(
                        rust_sha256_hex,
                        collect_bytes,
                        (&raw mut err_bytes).cast::<c_void>(),
                    )
                };
                if engine.is_null() {
                    let message = if err_bytes.is_empty() {
                        "原生图形引擎初始化失败".to_owned()
                    } else {
                        bytes_to_string(&err_bytes)
                    };
                    let _ = ready_tx.send(Err(message));
                    return;
                }
                let _ = ready_tx.send(Ok(()));
                while let Ok(command) = receiver.recv() {
                    match command {
                        WorkerCommand::Shutdown => break,
                        WorkerCommand::Observe {
                            include_screenshot,
                            include_ui_tree,
                            display_id,
                            crossdesk_path,
                            _crossdesk_lock,
                            reply,
                        } => {
                            let res = handle_observe(
                                engine,
                                include_screenshot,
                                include_ui_tree,
                                &display_id,
                                crossdesk_path.as_ref(),
                            );
                            let _ = reply.send(res);
                        }
                        WorkerCommand::FocusWindow {
                            window_fingerprint,
                            reply,
                        } => {
                            let res = handle_focus(engine, &window_fingerprint);
                            let _ = reply.send(res);
                        }
                        WorkerCommand::Invoke {
                            window_fingerprint,
                            automation_id,
                            name,
                            control_type,
                            target_fingerprint,
                            action,
                            crossdesk_path,
                            _crossdesk_lock,
                            reply,
                        } => {
                            let res = handle_invoke(
                                engine,
                                &window_fingerprint,
                                &automation_id,
                                &name,
                                &control_type,
                                &target_fingerprint,
                                &action,
                                crossdesk_path.as_ref(),
                            );
                            let _ = reply.send(res);
                        }
                        WorkerCommand::TypeText {
                            window_fingerprint,
                            automation_id,
                            name,
                            control_type,
                            target_fingerprint,
                            text,
                            crossdesk_path,
                            _crossdesk_lock,
                            reply,
                        } => {
                            let res = handle_type_text(
                                engine,
                                &window_fingerprint,
                                &automation_id,
                                &name,
                                &control_type,
                                &target_fingerprint,
                                &text,
                                crossdesk_path.as_ref(),
                            );
                            let _ = reply.send(res);
                        }
                        WorkerCommand::SendInput {
                            window_fingerprint,
                            input,
                            x,
                            y,
                            end,
                            crossdesk_path,
                            _crossdesk_lock,
                            reply,
                        } => {
                            let res = handle_send_input(
                                engine,
                                &window_fingerprint,
                                &input,
                                x,
                                y,
                                end,
                                crossdesk_path.as_ref(),
                            );
                            let _ = reply.send(res);
                        }
                    }
                }
                unsafe {
                    ro_visual_engine_free(engine);
                }
            })
            .map_err(|error| {
                VisualProviderError::Protocol(format!("启动图形 STA 线程失败：{error}"))
            })?;

        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(())) => Ok(Self {
                sender,
                thread: Some(thread),
            }),
            Ok(Err(message)) => {
                let _ = thread.join();
                Err(VisualProviderError::Protocol(message))
            }
            Err(_) => Err(VisualProviderError::Protocol(
                "图形 STA 线程初始化超时".into(),
            )),
        }
    }

    fn shutdown(&mut self) {
        let _ = self.sender.try_send(WorkerCommand::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn handle_observe(
    engine: *mut c_void,
    include_screenshot: bool,
    include_ui_tree: bool,
    display_id: &str,
    crossdesk_path: Option<&PathBuf>,
) -> Result<NativeObserveOutput, VisualProviderError> {
    let display_c = to_cstring(display_id)?;
    let cd_wide = wide_path(crossdesk_path);
    let mut json = Vec::new();
    let mut png = Vec::new();
    let mut err = Vec::new();
    let ok = unsafe {
        ro_visual_observe(
            engine,
            c_int::from(include_screenshot),
            c_int::from(include_ui_tree),
            display_c.as_ptr(),
            cd_wide.as_ref().map_or(std::ptr::null(), Vec::as_ptr),
            collect_bytes,
            (&raw mut json).cast::<c_void>(),
            collect_bytes,
            (&raw mut png).cast::<c_void>(),
            collect_bytes,
            (&raw mut err).cast::<c_void>(),
        )
    };
    if ok == 0 {
        return Err(VisualProviderError::Protocol(if err.is_empty() {
            "原生桌面观察失败".into()
        } else {
            bytes_to_string(&err)
        }));
    }
    Ok(NativeObserveOutput { json, png })
}

fn handle_focus(engine: *mut c_void, window_fp: &str) -> Result<Vec<u8>, VisualProviderError> {
    let fp_c = to_cstring(window_fp)?;
    let mut json = Vec::new();
    let mut err = Vec::new();
    let ok = unsafe {
        ro_visual_focus_window(
            engine,
            fp_c.as_ptr(),
            collect_bytes,
            (&raw mut json).cast::<c_void>(),
            collect_bytes,
            (&raw mut err).cast::<c_void>(),
        )
    };
    if ok == 0 {
        return Err(VisualProviderError::Rejected(bytes_to_string(&err)));
    }
    Ok(json)
}

#[allow(clippy::too_many_arguments)]
fn handle_invoke(
    engine: *mut c_void,
    window_fp: &str,
    auto_id: &str,
    name: &str,
    control_type: &str,
    target_fp: &str,
    action: &str,
    crossdesk_path: Option<&PathBuf>,
) -> Result<String, VisualProviderError> {
    let win_c = to_cstring(window_fp)?;
    let id_c = to_cstring(auto_id)?;
    let name_c = to_cstring(name)?;
    let type_c = to_cstring(control_type)?;
    let target_c = to_cstring(target_fp)?;
    let action_c = to_cstring(action)?;
    let cd_wide = wide_path(crossdesk_path);
    let mut pattern = Vec::new();
    let mut err = Vec::new();
    let ok = unsafe {
        ro_visual_invoke(
            engine,
            win_c.as_ptr(),
            id_c.as_ptr(),
            name_c.as_ptr(),
            type_c.as_ptr(),
            target_c.as_ptr(),
            action_c.as_ptr(),
            cd_wide.as_ref().map_or(std::ptr::null(), Vec::as_ptr),
            collect_bytes,
            (&raw mut pattern).cast::<c_void>(),
            collect_bytes,
            (&raw mut err).cast::<c_void>(),
        )
    };
    if ok == 0 {
        return Err(VisualProviderError::Rejected(bytes_to_string(&err)));
    }
    Ok(if pattern.is_empty() {
        "InvokePattern".to_owned()
    } else {
        bytes_to_string(&pattern)
    })
}

#[allow(clippy::too_many_arguments)]
fn handle_type_text(
    engine: *mut c_void,
    window_fp: &str,
    auto_id: &str,
    name: &str,
    control_type: &str,
    target_fp: &str,
    text: &str,
    crossdesk_path: Option<&PathBuf>,
) -> Result<String, VisualProviderError> {
    let win_c = to_cstring(window_fp)?;
    let id_c = to_cstring(auto_id)?;
    let name_c = to_cstring(name)?;
    let type_c = to_cstring(control_type)?;
    let target_c = to_cstring(target_fp)?;
    let text_c = to_cstring(text)?;
    let cd_wide = wide_path(crossdesk_path);
    let mut method = Vec::new();
    let mut err = Vec::new();
    let ok = unsafe {
        ro_visual_type_text(
            engine,
            win_c.as_ptr(),
            id_c.as_ptr(),
            name_c.as_ptr(),
            type_c.as_ptr(),
            target_c.as_ptr(),
            text_c.as_ptr(),
            cd_wide.as_ref().map_or(std::ptr::null(), Vec::as_ptr),
            collect_bytes,
            (&raw mut method).cast::<c_void>(),
            collect_bytes,
            (&raw mut err).cast::<c_void>(),
        )
    };
    if ok == 0 {
        return Err(VisualProviderError::Rejected(bytes_to_string(&err)));
    }
    Ok(bytes_to_string(&method))
}

fn handle_send_input(
    engine: *mut c_void,
    window_fp: &str,
    input: &str,
    x: i32,
    y: i32,
    end: Option<(i32, i32)>,
    crossdesk_path: Option<&PathBuf>,
) -> Result<(), VisualProviderError> {
    let win_c = to_cstring(window_fp)?;
    let input_c = to_cstring(input)?;
    let cd_wide = wide_path(crossdesk_path);
    let (has_end, end_x, end_y) = end.map_or((0, 0, 0), |(ex, ey)| (1, ex, ey));
    let mut err = Vec::new();
    let ok = unsafe {
        ro_visual_send_input(
            engine,
            win_c.as_ptr(),
            input_c.as_ptr(),
            x,
            y,
            has_end,
            end_x,
            end_y,
            cd_wide.as_ref().map_or(std::ptr::null(), Vec::as_ptr),
            collect_bytes,
            (&raw mut err).cast::<c_void>(),
        )
    };
    if ok == 0 {
        return Err(VisualProviderError::Rejected(bytes_to_string(&err)));
    }
    Ok(())
}

/// 进程内常驻的原生 Windows 图形 STA 调度器，支持超时隔离与 `stop()` 优雅回收。
#[derive(Default)]
pub(crate) struct NativeVisualHost {
    worker: Arc<Mutex<Option<WorkerHandle>>>,
}

const NATIVE_CALL_TIMEOUT: Duration = Duration::from_secs(20);

impl NativeVisualHost {
    fn sender(&self) -> Result<mpsc::SyncSender<WorkerCommand>, VisualProviderError> {
        let mut guard = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_none() {
            *guard = Some(WorkerHandle::spawn()?);
        }
        Ok(guard.as_ref().expect("worker initialized").sender.clone())
    }

    fn reset_worker(&self) {
        let dropped = {
            let mut guard = self
                .worker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.take()
        };
        if let Some(mut handle) = dropped {
            // 超时或错误复位时不阻塞异步运行时，在后台回收线程。
            let _ = handle.sender.try_send(WorkerCommand::Shutdown);
            std::thread::spawn(move || {
                if let Some(thread) = handle.thread.take() {
                    let _ = thread.join();
                }
            });
        }
    }

    async fn dispatch<T>(
        &self,
        command: WorkerCommand,
        rx: tokio::sync::oneshot::Receiver<Result<T, VisualProviderError>>,
    ) -> Result<T, VisualProviderError> {
        let sender = self.sender()?;
        if sender.send(command).is_err() {
            self.reset_worker();
            return Err(VisualProviderError::Protocol(
                "原生图形 STA 线程已断开".into(),
            ));
        }
        match tokio::time::timeout(NATIVE_CALL_TIMEOUT, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                self.reset_worker();
                Err(VisualProviderError::Protocol(
                    "原生图形 STA 线程意外退出".into(),
                ))
            }
            Err(_) => {
                tracing::error!("native visual STA worker timed out after 20 seconds");
                self.reset_worker();
                Err(VisualProviderError::Protocol(
                    "原生图形操作超时（20 秒），已重置工作线程".into(),
                ))
            }
        }
    }

    pub(crate) async fn observe(
        &self,
        include_screenshot: bool,
        include_ui_tree: bool,
        display_id: Option<&str>,
    ) -> Result<NativeObserveOutput, VisualProviderError> {
        let crossdesk = open_validated_crossdesk_dll()?;
        let (crossdesk_path, crossdesk_lock) = match crossdesk {
            Some((path, lock)) => (Some(path), Some(lock)),
            None => (None, None),
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.dispatch(
            WorkerCommand::Observe {
                include_screenshot,
                include_ui_tree,
                display_id: display_id.unwrap_or_default().to_owned(),
                crossdesk_path,
                _crossdesk_lock: crossdesk_lock,
                reply: tx,
            },
            rx,
        )
        .await
    }

    pub(crate) async fn focus_window(
        &self,
        window_fingerprint: &str,
    ) -> Result<Vec<u8>, VisualProviderError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.dispatch(
            WorkerCommand::FocusWindow {
                window_fingerprint: window_fingerprint.to_owned(),
                reply: tx,
            },
            rx,
        )
        .await
    }

    pub(crate) async fn invoke(
        &self,
        window_fingerprint: &str,
        automation_id: &str,
        name: &str,
        control_type: &str,
        target_fingerprint: &str,
        action: &str,
    ) -> Result<String, VisualProviderError> {
        let crossdesk = open_validated_crossdesk_dll()?;
        let (crossdesk_path, crossdesk_lock) = match crossdesk {
            Some((path, lock)) => (Some(path), Some(lock)),
            None => (None, None),
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.dispatch(
            WorkerCommand::Invoke {
                window_fingerprint: window_fingerprint.to_owned(),
                automation_id: automation_id.to_owned(),
                name: name.to_owned(),
                control_type: control_type.to_owned(),
                target_fingerprint: target_fingerprint.to_owned(),
                action: action.to_owned(),
                crossdesk_path,
                _crossdesk_lock: crossdesk_lock,
                reply: tx,
            },
            rx,
        )
        .await
    }

    pub(crate) async fn type_text(
        &self,
        window_fingerprint: &str,
        automation_id: &str,
        name: &str,
        control_type: &str,
        target_fingerprint: &str,
        text: &str,
    ) -> Result<String, VisualProviderError> {
        let crossdesk = open_validated_crossdesk_dll()?;
        let (crossdesk_path, crossdesk_lock) = match crossdesk {
            Some((path, lock)) => (Some(path), Some(lock)),
            None => (None, None),
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.dispatch(
            WorkerCommand::TypeText {
                window_fingerprint: window_fingerprint.to_owned(),
                automation_id: automation_id.to_owned(),
                name: name.to_owned(),
                control_type: control_type.to_owned(),
                target_fingerprint: target_fingerprint.to_owned(),
                text: text.to_owned(),
                crossdesk_path,
                _crossdesk_lock: crossdesk_lock,
                reply: tx,
            },
            rx,
        )
        .await
    }

    pub(crate) async fn send_input(
        &self,
        window_fingerprint: &str,
        input: &str,
        x: i32,
        y: i32,
        end: Option<(i32, i32)>,
    ) -> Result<(), VisualProviderError> {
        let crossdesk = open_validated_crossdesk_dll()?;
        let (crossdesk_path, crossdesk_lock) = match crossdesk {
            Some((path, lock)) => (Some(path), Some(lock)),
            None => (None, None),
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.dispatch(
            WorkerCommand::SendInput {
                window_fingerprint: window_fingerprint.to_owned(),
                input: input.to_owned(),
                x,
                y,
                end,
                crossdesk_path,
                _crossdesk_lock: crossdesk_lock,
                reply: tx,
            },
            rx,
        )
        .await
    }

    pub(crate) fn stop(&self) {
        let dropped = {
            let mut guard = self
                .worker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.take()
        };
        if let Some(mut handle) = dropped {
            handle.shutdown();
        }
    }
}

impl Drop for NativeVisualHost {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
pub(crate) mod selftest {
    use super::*;

    pub(crate) fn dpi() -> u32 {
        unsafe { ro_visual_selftest_dpi() }
    }

    pub(crate) fn input_struct_size() -> usize {
        unsafe { ro_visual_selftest_input_size() }
    }

    pub(crate) fn gui_thread_info_size() -> usize {
        unsafe { ro_visual_selftest_guithreadinfo_size() }
    }

    pub(crate) fn rejects_control_char() -> bool {
        unsafe { ro_visual_selftest_rejects_control_char() != 0 }
    }
}
