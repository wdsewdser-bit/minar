//! System browser discovery and Job Object lifetime (never shares a user's normal profile).
use super::Result;
use std::{
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::Arc,
    time::Duration,
};

pub fn executable() -> Result<PathBuf> {
    if cfg!(windows) {
        for product in [
            "Microsoft/Edge/Application/msedge.exe",
            "Google/Chrome/Application/chrome.exe",
        ] {
            for root in ["PROGRAMFILES(X86)", "PROGRAMFILES", "LOCALAPPDATA"] {
                if let Some(root) = std::env::var_os(root) {
                    let p = PathBuf::from(root).join(product);
                    if is_launcher(&p) {
                        return Ok(p);
                    }
                }
            }
        }
    } else {
        if let Some(p) = std::env::var_os("PATH").and_then(|path| find_on_path(&path)) {
            return Ok(p);
        }
        if cfg!(target_os = "macos") {
            for app in [
                "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                "/Applications/Chromium.app/Contents/MacOS/Chromium",
            ] {
                let p = PathBuf::from(app);
                if is_launcher(&p) {
                    return Ok(p);
                }
            }
        }
    }
    Err("System Edge/Chrome not found".into())
}

fn is_launcher(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    // A non-executable file must not mask a later working installation.
    // Check the current user's access, not just whether any execute bit is set.
    #[cfg(unix)]
    {
        rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Linux/macOS installs put the browser launcher on PATH rather than under Program Files.
/// Empty or relative entries resolve against the server's cwd, so they are skipped.
fn find_on_path(path: &std::ffi::OsStr) -> Option<PathBuf> {
    const NAMES: [&str; 6] = [
        "microsoft-edge",
        "microsoft-edge-stable",
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
    ];
    NAMES.iter().find_map(|name| {
        std::env::split_paths(path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(name))
            .find(|p| is_launcher(p))
    })
}

pub struct LocalProcess {
    child: Child,
    #[cfg(windows)]
    job: crate::JobObject,
}
impl LocalProcess {
    pub fn spawn(profile: &Path, headed: bool) -> Result<Self> {
        std::fs::create_dir_all(profile).map_err(|e| e.to_string())?;
        // A previous clean/crashed process may have left an obsolete endpoint.
        let port = profile.join("DevToolsActivePort");
        if port.exists() {
            std::fs::remove_file(port).map_err(|e| e.to_string())?;
        }
        let mut cmd = harness_process::command(executable()?);
        cmd.args(args(profile, headed))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(
                std::fs::File::create(profile.join("browser-stderr.log"))
                    .map_err(|e| e.to_string())?,
            );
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
impl Drop for LocalProcess {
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

use harness_process::keeper::{KeeperProcesses, ProcessOutput, ProcessStatus, SpawnProcess};
fn args(profile: &Path, headed: bool) -> Vec<String> {
    let mut args = vec![format!("--user-data-dir={}", profile.display())];
    args.extend(
        [
            "--remote-debugging-port=0",
            "--remote-debugging-address=127.0.0.1",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-background-mode",
            "--disable-features=msEdgeSidebarV2",
            "--window-size=1280,900",
        ]
        .map(str::to_owned),
    );
    if !headed {
        args.push("--headless=new".into());
    }
    args.push("about:blank".into());
    args
}

/// Only Local owns a child. Dropping a Keeper handle disconnects the brain, not Chromium.
pub(super) enum Process {
    Local(LocalProcess),
    Keeper {
        keeper: Arc<dyn KeeperProcesses>,
        id: String,
        pid: u32,
        endpoint: String,
        stopped: bool,
    },
}
impl Process {
    fn from_status(keeper: Arc<dyn KeeperProcesses>, id: String, s: ProcessStatus) -> Result<Self> {
        if !s.running {
            return Err("keeper browser process is not running".into());
        }
        let endpoint = s
            .endpoint
            .ok_or("keeper browser has no DevTools endpoint")?;
        Ok(Self::Keeper {
            keeper,
            id,
            pid: s.pid,
            endpoint,
            stopped: false,
        })
    }
    pub fn spawn(
        profile: &Path,
        headed: bool,
        keeper: Option<Arc<dyn KeeperProcesses>>,
    ) -> Result<Self> {
        let Some(keeper) = keeper else {
            return LocalProcess::spawn(profile, headed).map(Self::Local);
        };
        // One shared browser per brain. A deliberate headed/headless restart uses the same key.
        let id = "browser".to_string();
        let status = keeper
            .spawn(SpawnProcess {
                id: id.clone(),
                program: executable()?,
                args: args(profile, headed),
                cwd: None,
                env: vec![],
                output: ProcessOutput::Browser {
                    profile: profile.to_owned(),
                },
                windows_raw_arg: None,
            })
            .map_err(|e| e.to_string())?;
        Self::from_status(keeper, id, status)
    }
    pub fn reconnect(keeper: Arc<dyn KeeperProcesses>, pid: u32) -> Result<Self> {
        let id = "browser".to_string();
        let status = keeper.status(&id).map_err(|e| e.to_string())?;
        if status.pid != pid {
            return Err("keeper browser PID changed; cannot restore tabs".into());
        }
        Self::from_status(keeper, id, status)
    }
    pub fn keeper(&self) -> Option<Arc<dyn KeeperProcesses>> {
        match self {
            Self::Keeper { keeper, .. } => Some(keeper.clone()),
            Self::Local(_) => None,
        }
    }
    pub fn pid(&self) -> u32 {
        match self {
            Self::Local(p) => p.pid(),
            Self::Keeper { pid, .. } => *pid,
        }
    }
    pub fn alive(&mut self) -> bool {
        match self {
            Self::Local(p) => p.alive(),
            Self::Keeper { keeper, id, .. } => keeper.status(id).is_ok_and(|s| s.running),
        }
    }
    /// A user can close the last headed window. Forget only a confirmed exited keeper
    /// entry so the next tool call can launch it again on the same profile.
    pub fn exited(&mut self) -> bool {
        match self {
            Self::Local(p) => !p.alive(),
            Self::Keeper { keeper, id, .. } => {
                keeper.status(id).is_ok_and(|s| !s.running) && keeper.forget(id).is_ok()
            }
        }
    }
    pub fn terminate(&mut self) -> bool {
        match self {
            Self::Local(p) => p.terminate(),
            Self::Keeper {
                keeper,
                id,
                stopped,
                ..
            } => {
                if *stopped {
                    return true;
                }
                if keeper.stop(id).is_ok_and(|s| !s.running) {
                    *stopped = keeper.forget(id).is_ok();
                }
                *stopped
            }
        }
    }
    pub async fn endpoint(&mut self, profile: &Path) -> Result<String> {
        match self {
            Self::Local(p) => p.endpoint(profile).await,
            Self::Keeper { endpoint, .. } => Ok(endpoint.clone()),
        }
    }
}

/// A failed/cancelled fresh launch has no logical tab owner; do not strand it.
/// Reattach never uses this guard: a failed candidate must not stop the old process.
pub(super) struct Starting(pub Option<Process>);
impl Drop for Starting {
    fn drop(&mut self) {
        if let Some(p @ Process::Keeper { .. }) = self.0.as_mut() {
            p.terminate();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_launcher(path: &Path) {
        std::fs::write(path, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn find_on_path_skips_non_executable_files() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let blocked = first.path().join("chromium");
        std::fs::write(&blocked, "").unwrap();
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o600)).unwrap();
        let path = std::env::join_paths([first.path(), second.path()]).unwrap();
        assert_eq!(find_on_path(&path), None);

        let launcher = second.path().join("launcher");
        write_launcher(&launcher);
        let chromium = second.path().join("chromium");
        symlink(&launcher, &chromium).unwrap();
        assert_eq!(find_on_path(&path), Some(chromium));
    }

    #[test]
    fn find_on_path_locates_chromium_launchers() {
        let empty = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let chromium = bin.path().join("chromium");
        write_launcher(&chromium);
        let path = std::env::join_paths([empty.path(), bin.path()]).unwrap();
        assert_eq!(find_on_path(&path), Some(chromium));
        let path = std::env::join_paths([empty.path()]).unwrap();
        assert_eq!(find_on_path(&path), None);

        let cwd = std::env::current_dir().unwrap();
        let local = tempfile::tempdir_in(&cwd).unwrap();
        write_launcher(&local.path().join("chromium"));
        let relative = local.path().strip_prefix(&cwd).unwrap();
        let path = std::env::join_paths([relative, empty.path()]).unwrap();
        assert_eq!(find_on_path(&path), None);
    }
}
