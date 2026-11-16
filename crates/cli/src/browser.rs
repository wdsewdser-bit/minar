//! 默认浏览器打开：URL 由固定回环地址和十六进制令牌构成 / Default browser launcher: fixed loopback URL and hex token only.
use std::{io, process::{Command, Stdio}};

/// 不接受任意 URL，避免命令行注入 / Never accept arbitrary URLs; prevent command-line injection.
pub fn local_url(port: u16, token: &str) -> io::Result<String> {
    if port == 0 || token.len() != 64 || !token.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid local login"));
    }
    Ok(format!("http://127.0.0.1:{port}/#local={token}"))
}
pub fn open_local(port: u16, token: &str) -> io::Result<()> {
    let url = local_url(port, token)?;
    // explorer 直接接收参数，不经过 cmd 解释 / Explorer receives a literal argument; no cmd interpolation.
    #[cfg(windows)]
    let mut command = Command::new("explorer.exe");
    #[cfg(target_os = "macos")]
    let mut command = Command::new("open");
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut command = Command::new("xdg-open");
    command.arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn browser_url_is_loopback_fragment_and_rejects_shell_metacharacters() {
        let token = "a".repeat(64);
        assert_eq!(local_url(8787, &token).unwrap(), format!("http://127.0.0.1:8787/#local={token}"));
        for bad in ["&calc".to_owned(), "a".repeat(63), format!("{}&", "a".repeat(63))] {
            assert!(local_url(8787, &bad).is_err());
        }
        assert!(local_url(0, &token).is_err());
    }
}
