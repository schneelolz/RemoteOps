//! 实例目录与内置工具文件的系统访问控制。

use super::DeviceError;
#[cfg(windows)]
use std::os::windows::io::FromRawHandle;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
#[cfg(windows)]
use windows::{
    Win32::{
        Foundation::{CloseHandle, GENERIC_WRITE, HANDLE, HLOCAL, LocalFree},
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            },
            GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
            TOKEN_USER, TokenUser,
        },
        Storage::FileSystem::{CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_TEMPORARY, FILE_SHARE_READ},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    },
    core::{PCWSTR, PWSTR},
};

pub(super) fn protect_directory(path: &Path) -> Result<(), DeviceError> {
    std::fs::create_dir_all(path).map_err(|_| DeviceError::Operation("无法创建实例目录".into()))?;
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        use windows::Win32::Security::{
            DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, SetFileSecurityW,
        };
        let sid = current_sid()?;
        let sddl: Vec<_> = format!("D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let path = windows_long_path(path);
        let name: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SDDL 只包含系统生成的 SID，缓冲直到系统调用结束保持有效。
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                1,
                &raw mut descriptor,
                None,
            )
        }
        .map_err(|_| DeviceError::Operation("无法构造实例目录 ACL".into()))?;
        // 只收紧 DACL，不改变所有者；调用后释放系统分配的描述符。
        let result = unsafe {
            SetFileSecurityW(
                PCWSTR(name.as_ptr()),
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                descriptor,
            )
        }
        .ok();
        unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
        result.map_err(|_| DeviceError::Operation("无法保护实例目录 ACL".into()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|_| DeviceError::Operation("无法保护实例目录权限".into()))?;
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn current_sid() -> Result<String, DeviceError> {
    struct Token(HANDLE);
    impl Drop for Token {
        fn drop(&mut self) {
            // 仅关闭 OpenProcessToken 成功返回的自有句柄，不关闭进程伪句柄。
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
    let failed = || DeviceError::Operation("无法核对当前 Windows 身份".to_owned());
    let mut handle = HANDLE::default();
    // 当前进程伪句柄仅用于查询；返回 token 由局部 RAII 关闭。
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut handle) }
        .map_err(|_| failed())?;
    let token = Token(handle);
    let mut required = 0;
    // 首次只获取长度；系统预期返回缓冲不足，不读取空指针。
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &raw mut required) };
    if required == 0 || required > 65_536 {
        return Err(failed());
    }
    // usize 保证 TOKEN_USER 的指针对齐，缓冲在 SID 转换结束前保持存活。
    let mut buffer = vec![0_usize; (required as usize).div_ceil(std::mem::size_of::<usize>())];
    let capacity =
        u32::try_from(buffer.len() * std::mem::size_of::<usize>()).map_err(|_| failed())?;
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            capacity,
            &raw mut required,
        )
    }
    .map_err(|_| failed())?;
    if (required as usize) < std::mem::size_of::<TOKEN_USER>() || required > capacity {
        return Err(failed());
    }
    // 成功的 TokenUser 查询保证结构及其内部 SID 位于仍存活的系统输出缓冲。
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    let mut sid = PWSTR::null();
    unsafe { ConvertSidToStringSidW(user.User.Sid, &raw mut sid) }.map_err(|_| failed())?;
    // API 保证成功时返回 NUL 结尾 UTF-16；所有返回路径释放 LocalAlloc 内存。
    let text = unsafe { sid.to_string() };
    unsafe { LocalFree(Some(HLOCAL(sid.0.cast()))) };
    text.map_err(|_| failed())
}

#[cfg(windows)]
pub(super) fn create_private_file(path: &Path, sid: &str) -> Result<std::fs::File, DeviceError> {
    use std::os::windows::ffi::OsStrExt as _;
    let sddl: Vec<_> = format!("D:P(A;;FA;;;{sid})")
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let path = windows_long_path(path);
    let name: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SDDL 缓冲以 NUL 终止且贯穿调用；返回描述符由 LocalFree 释放。
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            1,
            &raw mut descriptor,
            None,
        )
    }
    .map_err(|_| DeviceError::Operation("无法创建私有文件访问控制".to_owned()))?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>())
            .expect("系统结构大小为DWORD"),
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    // CREATE_NEW 拒绝已有文件；DACL 在创建操作中生效，句柄不继承给子进程。
    let handle = unsafe {
        CreateFileW(
            PCWSTR(name.as_ptr()),
            GENERIC_WRITE.0,
            FILE_SHARE_READ,
            Some(&raw const attributes),
            CREATE_NEW,
            FILE_ATTRIBUTE_TEMPORARY,
            None,
        )
    };
    unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    let handle = handle.map_err(|error| {
        DeviceError::Operation(format!("无法创建私有文件（{}）：{error}", path.display()))
    })?;
    // 成功的独占所有权句柄移交 File，之后只由 File 关闭一次。
    Ok(unsafe { std::fs::File::from_raw_handle(handle.0) })
}

#[cfg(windows)]
pub(crate) fn windows_long_path(path: &Path) -> PathBuf {
    let normalized = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    let Some(text) = normalized.to_str() else {
        return normalized;
    };
    if text.starts_with(r"\\?\") || !normalized.is_absolute() {
        return normalized;
    }
    let text = text.replace('/', "\\");
    if let Some(unc) = text.strip_prefix(r"\\") {
        PathBuf::from(format!(r"\\?\UNC\{unc}"))
    } else {
        PathBuf::from(format!(r"\\?\{text}"))
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::windows_long_path;
    use std::path::Path;

    #[test]
    fn windows_long_path_normalizes_separators_and_adds_extended_prefix() {
        let normal = windows_long_path(Path::new(r"C:/Temp/remoteops/../nested/file.part"));
        assert_eq!(normal, Path::new(r"\\?\C:\Temp\nested\file.part"));

        let unc = windows_long_path(Path::new(r"\\server\share\dir\file.part"));
        assert_eq!(unc, Path::new(r"\\?\UNC\server\share\dir\file.part"));

        let already = windows_long_path(Path::new(r"\\?\C:\Temp\file.part"));
        assert_eq!(already, Path::new(r"\\?\C:\Temp\file.part"));
    }
}
