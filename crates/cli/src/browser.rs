//! 默认浏览器打开：URL 由固定回环地址和十六进制令牌构成 / Default browser launcher: fixed loopback URL and hex token only.
use std::{io, process::Stdio};

/// 不接受任意 URL，避免命令行注入 / Never accept arbitrary URLs; prevent command-line injection.
pub fn local_url(port: u16, token: &str) -> io::Result<String> {
    if port == 0 || token.len() != 64 || !token.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid local login"));
    }
    Ok(format!("http://127.0.0.1:{port}/#local={token}"))
}
/// 构造打开命令：程序与参数分开传，URL 是单个字面参数，不经过 shell。
/// Windows 用 rundll32 url.dll,FileProtocolHandler 交给默认浏览器（explorer.exe 会把带片段的 URL 当路径打开文件管理器）。
/// Builds the launcher: program and args separate, URL is one literal argument, no shell.
/// On Windows, rundll32 url.dll,FileProtocolHandler hands http URLs (fragment included) to the default browser;
/// explorer.exe opened File Explorer instead for URLs with a fragment.
pub fn launcher(url: &str) -> (&'static str, Vec<String>) {
    #[cfg(windows)]
    return ("rundll32.exe", vec!["url.dll,FileProtocolHandler".to_owned(), url.to_owned()]);
    #[cfg(target_os = "macos")]
    return ("open", vec![url.to_owned()]);
    #[cfg(not(any(windows, target_os = "macos")))]
    return ("xdg-open", vec![url.to_owned()]);
}
pub fn open_local(port: u16, token: &str) -> io::Result<()> {
    let url = local_url(port, token)?;
    let (program, args) = launcher(&url);
    harness_process::command(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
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
    #[cfg(windows)]
    #[test]
    fn windows_launcher_uses_default_browser_handler_not_explorer() {
        let url = local_url(8787, &"b".repeat(64)).unwrap();
        let (program, args) = launcher(&url);
        assert_eq!(program, "rundll32.exe");
        assert_eq!(args, vec!["url.dll,FileProtocolHandler".to_owned(), url]);
    }
}
