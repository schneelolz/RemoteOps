use super::{DeviceError, PathBuf};
use std::{ffi::OsString, os::windows::ffi::OsStringExt as _};
use windows::Win32::{
    System::{Com::CoTaskMemFree, SystemInformation::GetSystemDirectoryW},
    UI::Shell::{FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
};

pub(super) fn system(relative: &str) -> Result<PathBuf, DeviceError> {
    let mut buffer = vec![0; 32_768];
    let size = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
    if size == 0 || size >= buffer.len() {
        return Err(DeviceError::Operation("无法取得 Windows 系统目录".into()));
    }
    Ok(PathBuf::from(OsString::from_wide(&buffer[..size])).join(relative))
}

pub(super) fn pwsh() -> Result<PathBuf, DeviceError> {
    let directory = unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None) }
        .map_err(|_| DeviceError::Operation("无法取得 Windows 程序目录".into()))?;
    let path = OsString::from_wide(unsafe { directory.as_wide() });
    unsafe { CoTaskMemFree(Some(directory.0.cast())) };
    Ok(PathBuf::from(path).join(r"PowerShell\7\pwsh.exe"))
}

pub(super) fn powershell_query(query: remoteops_domain::PowerShellQuery<'_>) -> String {
    format!(
        r"$env:PSModulePath = $PSHOME + '\Modules;' + [Environment]::SystemDirectory + '\WindowsPowerShell\v1.0\Modules'; & ($ExecutionContext.InvokeCommand.GetCommand('{}\{}', [System.Management.Automation.CommandTypes]'Cmdlet,Function')) {}",
        query.module, query.name, query.arguments
    )
}
