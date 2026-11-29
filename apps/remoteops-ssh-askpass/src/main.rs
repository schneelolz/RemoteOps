//! OpenSSH askpass 的单次本地凭据通道。

use std::io::{self, Read as _, Write as _};
use zeroize::Zeroizing;

fn main() -> std::process::ExitCode {
    let argument = std::env::args().nth(1);
    if argument.as_deref() == Some("--version") {
        println!("remoteops-ssh-askpass {}", env!("CARGO_PKG_VERSION"));
        return std::process::ExitCode::SUCCESS;
    }
    if argument.as_deref() == Some("--protocol-version") {
        print!("remoteops-askpass-channel-v2");
        return std::process::ExitCode::SUCCESS;
    }
    let result = std::env::var("REMOTEOPS_SSH_CHANNEL")
        .ok()
        .and_then(|name| {
            let source = connect(&name).ok()?;
            let value = read_password(source).ok()?;
            io::stdout().lock().write_all(&value).ok()
        });
    if result.is_some() {
        std::process::ExitCode::SUCCESS
    } else {
        std::process::ExitCode::FAILURE
    }
}

fn connect(name: &str) -> io::Result<impl io::Read> {
    if !name.strip_prefix("remoteops-ssh-").is_some_and(|id| {
        id.len() == 36
            && id
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    }) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .read(true)
            .security_qos_flags(0x10000)
            .open(format!(r"\\.\pipe\{name}"))
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::{
            linux::net::SocketAddrExt as _,
            unix::net::{SocketAddr, UnixStream},
        };
        UnixStream::connect_addr(&SocketAddr::from_abstract_name(name.as_bytes())?)
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        std::os::unix::net::UnixStream::connect(std::path::Path::new("/tmp").join(name))
    }
}

fn read_password(source: impl io::Read) -> io::Result<Zeroizing<Vec<u8>>> {
    let mut value = Zeroizing::new(Vec::new());
    source.take(65_538).read_to_end(&mut value)?;
    if value.len() > 65_537
        || value.pop() != Some(b'\n')
        || value.iter().any(|byte| matches!(byte, 0 | b'\r' | b'\n'))
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_named_channels_and_complete_single_responses_are_accepted() {
        assert!(connect("/tmp/plain-file").is_err());
        assert!(connect(r"remoteops-ssh-..\unsafe").is_err());
        assert_eq!(
            &**read_password("测试秘密\n".as_bytes()).unwrap(),
            "测试秘密".as_bytes()
        );
        for input in [b"partial".as_slice(), b"two\nlines\n", b"invalid\0\n"] {
            assert!(read_password(input).is_err());
        }
    }
}
