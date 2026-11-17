//! Start only the default local daemon, detached from this terminal; never replace an occupied port.
use super::{auth, Error, Result};
use std::{
    fs,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tokio::net::TcpStream;
// CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP：给 serve 一个隐藏控制台，子进程继承它而不各自弹窗。
// DETACHED_PROCESS 会让 CREATE_NO_WINDOW 失效，serve 的控制台子进程（git、agy 等）就会新开可见窗口。
// Hidden console for serve so console children inherit it; DETACHED_PROCESS would void CREATE_NO_WINDOW.
#[cfg(windows)]
const BACKGROUND_CREATION_FLAGS: u32 = 0x08000000 | 0x00000200;
struct Lock(std::path::PathBuf);
impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
pub async fn ensure_server(url: &str, no_autostart: bool) -> Result<()> {
    if no_autostart || !auth::is_loopback(url) {
        return Ok(());
    }
    let parsed = reqwest::Url::parse(url).map_err(|_| Error::usage("Invalid URL"))?;
    let port = crate::paths::default_port().map_err(Error::usage)?;
    if parsed.scheme() != "http" || parsed.port_or_known_default() != Some(port) {
        return Ok(());
    }
    // Probe IPv4 because serve's existing loopback listener is IPv4 (localhost may resolve ::1 first).
    if tokio::time::timeout(
        Duration::from_secs(2),
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .is_ok_and(|r| r.is_ok())
    {
        return Ok(());
    }
    let home = crate::paths::harness_home()?;
    fs::create_dir_all(home.join("logs"))?;
    let lock_path = home.join(format!("cli-start-{port}.lock"));
    let lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_path);
    let mut child = None;
    let mut guard = None;
    if let Ok(file) = lock {
        guard = Some((file, Lock(lock_path)));
        // A concurrent client may have finished while we acquired the start lock.
        if TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            let out = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(home.join("logs/cli-serve.out"))?;
            let err = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(home.join("logs/cli-serve.err"))?;
            let mut command = Command::new(std::env::current_exe()?);
            command
                .args(["serve", "--no-open"])
                .stdin(Stdio::null())
                .stdout(out)
                .stderr(err);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP (no DETACHED_PROCESS).
                command.creation_flags(BACKGROUND_CREATION_FLAGS);
            }
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                command.process_group(0);
            }
            let process = command.spawn()?;
            fs::write(
                home.join(format!("logs/cli-serve-{port}.pid")),
                process.id().to_string(),
            )?;
            eprintln!(
                "Starting local Harness (PID {}); logs: {}",
                process.id(),
                home.join("logs/cli-serve.err").display()
            );
            child = Some(process);
        }
    } else if !home.join(format!("cli-start-{port}.lock")).exists() {
        return Err(Error::client("Cannot acquire local daemon start lock"));
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|_| Error::client("HTTP initialization failed"))?;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Ok(response) = client
            .get(format!("http://127.0.0.1:{port}/healthz"))
            .send()
            .await
        {
            if response.status().is_success() {
                if let Ok(body) = response.text().await {
                    if serde_json::from_str::<serde_json::Value>(&body)
                        .ok()
                        .is_some_and(|v| v["ok"] == true && v["protocol_major"] == 1)
                    {
                        break;
                    }
                }
            }
        }
        if child
            .as_mut()
            .is_some_and(|p| p.try_wait().ok().flatten().is_some())
        {
            return Err(Error::client(
                "Local serve exited; inspect logs/cli-serve.err",
            ));
        }
        if Instant::now() >= deadline {
            return Err(Error::client("Local serve startup timed out; inspect logs/cli-serve.err (or stale cli-start lock)"));
        }
        tokio::select! {
            _=tokio::time::sleep(Duration::from_millis(100))=>{},
            _=tokio::signal::ctrl_c()=>return Err(Error::interrupted()),
        }
    }
    // Windows dropping Child closes its handle without killing it; Unix reap on a detached thread.
    #[cfg(unix)]
    if let Some(mut process) = child {
        std::thread::spawn(move || {
            let _ = process.wait();
        });
    }
    drop(guard);
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    #[test]
    fn background_serve_never_allocates_a_console() {
        use windows_sys::Win32::System::Threading::{
            CREATE_NEW_CONSOLE, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS,
        };
        assert_eq!(
            BACKGROUND_CREATION_FLAGS,
            CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
        );
        assert_eq!(BACKGROUND_CREATION_FLAGS & CREATE_NEW_CONSOLE, 0);
        // DETACHED_PROCESS 会让 CREATE_NO_WINDOW 失效 / DETACHED_PROCESS voids CREATE_NO_WINDOW.
        assert_eq!(BACKGROUND_CREATION_FLAGS & DETACHED_PROCESS, 0);
    }
    #[test]
    fn local_hosts_only() {
        for u in [
            "http://127.0.0.1:8787",
            "http://localhost:8787",
            "http://[::1]:8787",
        ] {
            assert!(auth::is_loopback(u));
        }
        for u in ["http://localhost.evil:8787", "http://192.168.1.1:8787"] {
            assert!(!auth::is_loopback(u));
        }
    }
}
