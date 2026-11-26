//! Start only the default local daemon, detached from this terminal; never replace an occupied port.
use super::{auth, Error, Result};
use std::{
    fs,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::net::TcpStream;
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
            // 部署脚本管理的端口：按部署记录启动当前正式版本（含 LAN 地址），而不是本 CLI 自己的二进制。
            // Port managed by deploy.ps1: relaunch the recorded release with its own arguments.
            let deployed = deployed_launch(&home, port);
            let mut command = match &deployed {
                Some(d) => {
                    let mut c = harness_process::command(&d.exe);
                    #[cfg(windows)]
                    {
                        use std::os::windows::process::CommandExt;
                        c.raw_arg(&d.arguments);
                    }
                    #[cfg(not(windows))]
                    c.args(d.arguments.split_whitespace());
                    if let Some(dir) = &d.working_dir {
                        c.current_dir(dir);
                    }
                    c
                }
                None => {
                    let mut c = harness_process::command(std::env::current_exe()?);
                    c.args(["serve", "--no-open"]);
                    c
                }
            };
            command
                .stdin(Stdio::null())
                .stdout(out)
                .stderr(err);
            #[cfg(windows)]
            {
                harness_process::set_windows_flags(&mut command, harness_process::CREATE_NEW_PROCESS_GROUP);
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
                "Starting local Harness{} (PID {}); logs: {}",
                deployed.as_ref().map(|d| format!(" from deployed release {}", d.exe.display())).unwrap_or_default(),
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
/// deploy.ps1 写下的当前正式版本启动信息 / Launch info of the current deployed release.
#[derive(Debug, PartialEq)]
struct DeployedLaunch {
    exe: std::path::PathBuf,
    arguments: String,
    working_dir: Option<std::path::PathBuf>,
}

/// 读 <home>/deploy-state-<port>.json；文件缺失、损坏或可执行文件不存在时返回 None，退回原行为。
fn deployed_launch(home: &std::path::Path, port: u16) -> Option<DeployedLaunch> {
    let raw = fs::read_to_string(home.join(format!("deploy-state-{port}.json"))).ok()?;
    let v: serde_json::Value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()?;
    let cur = &v["current"];
    let exe = std::path::PathBuf::from(cur["exe"].as_str()?);
    let arguments = cur["arguments"].as_str()?.to_owned();
    if !exe.is_file() || !arguments.contains("serve") {
        return None;
    }
    let working_dir = cur["working_dir"].as_str().map(std::path::PathBuf::from).filter(|p| p.is_dir());
    Some(DeployedLaunch { exe, arguments, working_dir })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deployed_launch_reads_state_and_falls_back() {
        let tmp = std::env::temp_dir().join(format!("harness-deploy-state-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        assert_eq!(deployed_launch(&tmp, 8787), None);
        let exe = tmp.join("harness.exe");
        let state = serde_json::json!({"current": {"exe": exe, "arguments": "serve --port 8787 --lan-address \"10.0.0.2\"", "working_dir": tmp}});
        fs::write(tmp.join("deploy-state-8787.json"), format!("\u{feff}{state}")).unwrap();
        assert_eq!(deployed_launch(&tmp, 8787), None, "missing exe must fall back");
        fs::write(&exe, b"x").unwrap();
        let d = deployed_launch(&tmp, 8787).expect("state with existing exe");
        assert_eq!(d.exe, exe);
        assert!(d.arguments.contains("--lan-address"));
        assert_eq!(d.working_dir.as_deref(), Some(tmp.as_path()));
        assert_eq!(deployed_launch(&tmp, 18791), None, "other ports unaffected");
        fs::write(tmp.join("deploy-state-8787.json"), "not json").unwrap();
        assert_eq!(deployed_launch(&tmp, 8787), None);
        let _ = fs::remove_dir_all(&tmp);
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
