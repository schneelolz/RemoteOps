use super::{DeviceError, ManagedChild};
use std::io;
use tokio::io::AsyncWriteExt as _;
use zeroize::Zeroizing;

#[allow(dead_code)]
pub(super) struct PasswordChannel {
    pub(super) name: String,
    password: Zeroizing<String>,
    #[cfg(windows)]
    server: std::os::windows::io::OwnedHandle,
    #[cfg(unix)]
    server: tokio::net::UnixListener,
}

#[allow(dead_code)]
impl PasswordChannel {
    pub(super) fn new(password: Zeroizing<String>) -> Result<Self, DeviceError> {
        if password.len() > 65_536 || password.contains(['\r', '\n', '\0']) {
            return Err(DeviceError::InvalidInput(
                "SSH 密码过长或包含换行或 NUL".into(),
            ));
        }
        let name = format!("remoteops-ssh-{}", remoteops_domain::RequestId::new());
        #[cfg(windows)]
        let server = create_windows_pipe(&name);
        #[cfg(target_os = "linux")]
        let server = tokio::net::UnixListener::bind(format!("\0{name}"));
        #[cfg(all(unix, not(target_os = "linux")))]
        let server = tokio::net::UnixListener::bind(std::path::Path::new("/tmp").join(&name));
        let server =
            server.map_err(|_| DeviceError::Operation("无法创建 SSH 本地凭据通道".into()))?;
        Ok(Self {
            name,
            password,
            server,
        })
    }

    #[cfg(windows)]
    pub(super) fn plink_path(&self) -> String {
        format!(r"\\.\pipe\{}", self.name)
    }

    #[cfg(windows)]
    async fn deliver(self, job: &win32job::Job) -> io::Result<()> {
        use std::os::windows::io::{AsRawHandle as _, IntoRawHandle as _};
        use windows::Win32::{
            Foundation::{CloseHandle, HANDLE},
            System::{
                JobObjects::IsProcessInJob,
                Pipes::GetNamedPipeClientProcessId,
                Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
            },
        };
        // 只在子进程启动成功后登记异步 I/O；未使用的管道随 OwnedHandle 同步关闭。
        let mut server = unsafe {
            tokio::net::windows::named_pipe::NamedPipeServer::from_raw_handle(
                self.server.into_raw_handle(),
            )
        }?;
        server.connect().await?;
        let mut peer = 0;
        unsafe { GetNamedPipeClientProcessId(HANDLE(server.as_raw_handle()), &raw mut peer) }?;
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, peer) }?;
        let mut member = windows::core::BOOL::default();
        let checked =
            unsafe { IsProcessInJob(process, Some(HANDLE(job.handle() as _)), &raw mut member) };
        unsafe { CloseHandle(process) }?;
        checked?;
        if !member.as_bool() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        server.write_all(self.password.as_bytes()).await?;
        server.write_all(b"\n").await
    }

    #[cfg(unix)]
    async fn deliver(self, parent: u32) -> io::Result<()> {
        let (mut stream, _) = self.server.accept().await?;
        let peer = stream
            .peer_cred()?
            .pid()
            .ok_or(io::ErrorKind::PermissionDenied)?;
        #[cfg(target_os = "linux")]
        let actual_parent = tokio::fs::read_to_string(format!("/proc/{peer}/status"))
            .await?
            .lines()
            .find_map(|line| {
                line.strip_prefix("PPid:")
                    .and_then(|value| value.trim().parse::<u32>().ok())
            });
        #[cfg(not(target_os = "linux"))]
        let actual_parent = {
            let output = tokio::process::Command::new("/bin/ps")
                .args(["-o", "ppid=", "-p", &peer.to_string()])
                .output()
                .await?;
            std::str::from_utf8(&output.stdout)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok())
        };
        if actual_parent != Some(parent) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        stream.write_all(self.password.as_bytes()).await?;
        stream.write_all(b"\n").await
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
impl Drop for PasswordChannel {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(std::path::Path::new("/tmp").join(&self.name));
    }
}

#[cfg(windows)]
#[allow(dead_code)]
fn create_windows_pipe(name: &str) -> io::Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{FromRawHandle as _, OwnedHandle};
    use windows::{
        Win32::{
            Storage::FileSystem::{
                FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_OUTBOUND,
            },
            System::Pipes::{CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS},
        },
        core::HSTRING,
    };
    let name = HSTRING::from(format!(r"\\.\pipe\{name}"));
    // 仅本机、单实例、只写。成功时由 OwnedHandle 独占新建的句柄。
    let handle = unsafe {
        CreateNamedPipeW(
            &name,
            PIPE_ACCESS_OUTBOUND | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_REJECT_REMOTE_CLIENTS,
            1,
            65_537,
            0,
            0,
            None,
        )
    };
    if handle.is_invalid() {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

impl ManagedChild {
    pub(super) async fn wait_with_password(
        &mut self,
        channel: Option<PasswordChannel>,
    ) -> io::Result<std::process::ExitStatus> {
        let Some(channel) = channel else {
            return self.wait_for_parent().await;
        };
        #[cfg(windows)]
        let delivery = channel.deliver(self.job.as_ref().ok_or(io::ErrorKind::PermissionDenied)?);
        #[cfg(unix)]
        let delivery = channel.deliver(self.inner.id().ok_or(io::ErrorKind::NotFound)?);
        #[cfg(windows)]
        let wait = self.inner.inner_mut().wait();
        #[cfg(unix)]
        let wait = self.inner.wait();
        tokio::pin!(wait);
        tokio::select! {
            result = &mut wait => result,
            result = delivery => { result?; wait.await }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;

    const FIXTURE: &str = "SSH通道测试";
    const PEER: &str = "ssh_credential::tests::fixture_peer";

    #[cfg(windows)]
    fn connect(name: &str) -> io::Result<impl io::Read> {
        std::fs::File::open(format!(r"\\.\pipe\{name}"))
    }

    #[cfg(target_os = "linux")]
    fn connect(name: &str) -> io::Result<impl io::Read> {
        use std::os::{
            linux::net::SocketAddrExt as _,
            unix::net::{SocketAddr, UnixStream},
        };
        UnixStream::connect_addr(&SocketAddr::from_abstract_name(name.as_bytes())?)
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    fn connect(name: &str) -> io::Result<impl io::Read> {
        std::os::unix::net::UnixStream::connect(std::path::Path::new("/tmp").join(name))
    }

    #[test]
    fn fixture_peer() {
        let Ok(name) = std::env::var("REMOTEOPS_TEST_SSH_CHANNEL") else {
            return;
        };
        if std::env::var_os("REMOTEOPS_TEST_SSH_CHILD").is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", PEER])
                .env("REMOTEOPS_TEST_SSH_CHILD", "1")
                .status()
                .unwrap();
            assert!(status.success());
        } else {
            let mut response = String::new();
            connect(&name)
                .unwrap()
                .read_to_string(&mut response)
                .unwrap();
            assert_eq!(response, format!("{FIXTURE}\n"));
        }
    }

    #[tokio::test]
    async fn password_is_delivered_once_to_the_managed_process_tree() {
        let channel = PasswordChannel::new(Zeroizing::new(FIXTURE.into())).unwrap();
        let name = channel.name.clone();
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", PEER])
            .env("REMOTEOPS_TEST_SSH_CHANNEL", &name);
        let mut child = crate::spawn_managed_process(command).unwrap();
        let status = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            child.wait_with_password(Some(channel)),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(status.success());
        assert!(connect(&name).is_err());
    }

    #[tokio::test]
    async fn unrelated_peer_and_abandoned_channel_disclose_no_bytes() {
        assert!(PasswordChannel::new(Zeroizing::new("two\nlines".into())).is_err());
        let channel = PasswordChannel::new(Zeroizing::new(FIXTURE.into())).unwrap();
        let name = channel.name.clone();
        let peer = tokio::task::spawn_blocking(move || {
            let mut response = Vec::new();
            let _ = connect(&name).unwrap().read_to_end(&mut response);
            response
        });
        #[cfg(windows)]
        let result = channel.deliver(&win32job::Job::create().unwrap()).await;
        #[cfg(unix)]
        let result = channel.deliver(std::process::id()).await;
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(peer.await.unwrap().len(), 0);
        let abandoned = PasswordChannel::new(Zeroizing::new(FIXTURE.into())).unwrap();
        let name = abandoned.name.clone();
        drop(abandoned);
        assert!(connect(&name).is_err());
    }
}
