//! System browser discovery and Job Object lifetime (never shares a user's normal profile).
use super::Result;
use std::{
    path::{Path, PathBuf},
    process::{Child, Stdio},
    time::Duration,
};

pub fn executable() -> Result<PathBuf> {
    for product in [
        "Microsoft/Edge/Application/msedge.exe",
        "Google/Chrome/Application/chrome.exe",
    ] {
        for root in ["PROGRAMFILES(X86)", "PROGRAMFILES", "LOCALAPPDATA"] {
            if let Some(root) = std::env::var_os(root) {
                let p = PathBuf::from(root).join(product);
                if p.is_file() {
                    return Ok(p);
                }
            }
        }
    }
    Err("System Edge/Chrome not found".into())
}

pub struct Process {
    child: Child,
    #[cfg(windows)]
    job: crate::JobObject,
}
impl Process {
    pub fn spawn(profile: &Path, headed: bool) -> Result<Self> {
        std::fs::create_dir_all(profile).map_err(|e| e.to_string())?;
        // A previous clean/crashed process may have left an obsolete endpoint.
        let port = profile.join("DevToolsActivePort");
        if port.exists() {
            std::fs::remove_file(port).map_err(|e| e.to_string())?;
        }
        let mut cmd = harness_process::command(executable()?);
        cmd.arg(format!("--user-data-dir={}", profile.display()))
            .args([
                "--remote-debugging-port=0",
                "--remote-debugging-address=127.0.0.1",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-mode",
                "--disable-features=msEdgeSidebarV2",
                "--window-size=1280,900",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(
                std::fs::File::create(profile.join("browser-stderr.log"))
                    .map_err(|e| e.to_string())?,
            );
        if !headed {
            cmd.arg("--headless=new");
        }
        cmd.arg("about:blank");
        #[cfg(windows)]
        {
            let job = crate::JobObject::new().map_err(|e| e.to_string())?;
            let child =
                crate::windows_process::spawn_in_job(&mut cmd, &job).map_err(|e| e.to_string())?;
            Ok(Self { child, job })
        }
        #[cfg(not(windows))]
        {
            let child = cmd.spawn().map_err(|e| e.to_string())?;
            Ok(Self { child })
        }
    }
    pub fn pid(&self) -> u32 {
        self.child.id()
    }
    pub fn terminate(&mut self) -> bool {
        #[cfg(windows)]
        {
            let _ = self.job.terminate(1);
            return self.job.wait_until_empty(Duration::from_secs(2));
        }
        #[cfg(not(windows))]
        {
            let _ = self.child.kill();
            self.child.wait().is_ok()
        }
    }
    /// Edge 158 起的启动进程会把浏览器交给子进程后以 0 退出；Windows 上以 Job 内是否还有进程为准。
    /// Edge's launcher may hand off and exit 0; on Windows the browser is alive while its job has processes.
    pub fn alive(&mut self) -> bool {
        if self.child.try_wait().ok().flatten().is_none() {
            return true;
        }
        #[cfg(windows)]
        {
            self.job.active_process_count().is_ok_and(|n| n > 0)
        }
        #[cfg(not(windows))]
        {
            false
        }
    }
    pub async fn endpoint(&mut self, profile: &Path) -> Result<String> {
        for _ in 0..120 {
            if !self.alive() {
                let log =
                    std::fs::read_to_string(profile.join("browser-stderr.log")).unwrap_or_default();
                return Err(format!("Browser exited before DevToolsActivePort was written (profile may be in use): {}",log.chars().take(2000).collect::<String>()));
            }
            if let Ok(text) = std::fs::read_to_string(profile.join("DevToolsActivePort")) {
                let mut lines = text.lines();
                if let (Some(port), Some(path)) = (
                    lines.next().and_then(|s| s.parse::<u16>().ok()),
                    lines.next(),
                ) {
                    if path.starts_with("/devtools/browser/") {
                        return Ok(format!("ws://127.0.0.1:{port}{path}"));
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err("Timed out reading DevToolsActivePort".into())
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            let _ = self.job.terminate(1);
            let _ = self.job.wait_until_empty(Duration::from_secs(2));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
