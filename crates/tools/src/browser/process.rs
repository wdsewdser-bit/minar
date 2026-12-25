//! System browser discovery and Job Object lifetime (never shares a user's normal profile).
use super::Result;
use harness_process::browser;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub(crate) fn executable() -> Result<PathBuf> {
    if cfg!(windows) {
        for product in ["Microsoft/Edge/Application/msedge.exe", "Google/Chrome/Application/chrome.exe"] {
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
        std::env::split_paths(path).filter(|dir| dir.is_absolute()).map(|dir| dir.join(name)).find(|p| is_launcher(p))
    })
}

/// A browser that finds its profile locked exits at once. One that was ended here lets go of it: usually at once, on a
/// busy machine after half a minute, so the caller limits that wait. The browser of somebody else may never let go.
async fn wait_for_profile(profile: &Path) {
    /// The profiles that were free when a browser was started here.
    static OURS: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
    let ours = OURS.lock().unwrap().contains(profile);
    let patience = tokio::time::Instant::now() + Duration::from_secs(2);
    while !browser::wait_until_free(profile, Duration::ZERO) {
        if !ours && tokio::time::Instant::now() >= patience {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    OURS.lock().unwrap().insert(profile.to_owned());
}

pub(crate) struct LocalProcess {
    child: Child,
    #[cfg(windows)]
    job: crate::JobObject,
}
impl LocalProcess {
    pub(crate) async fn spawn(profile: &Path, headed: bool) -> Result<Self> {
        wait_for_profile(profile).await;
        let log = browser::prepare(profile).map_err(|e| e.to_string())?;
        let mut cmd = harness_process::command(executable()?);
        cmd.args(args(profile, headed)).stdin(Stdio::null()).stdout(Stdio::null()).stderr(log);
        #[cfg(windows)]
        {
            let job = crate::JobObject::new().map_err(|e| e.to_string())?;
            let child = crate::process_tree::spawn_in_job(&mut cmd, &job).map_err(|e| e.to_string())?;
            Ok(Self { child, job })
        }
        #[cfg(not(windows))]
        {
            let child = cmd.spawn().map_err(|e| e.to_string())?;
            Ok(Self { child })
        }
    }
    pub(crate) fn pid(&self) -> u32 {
        self.child.id()
    }
    pub(crate) fn terminate(&mut self) -> bool {
        #[cfg(windows)]
        {
            let _ = self.job.terminate(1);
            self.job.wait_until_empty(Duration::from_secs(2))
        }
        #[cfg(not(windows))]
        {
            let _ = self.child.kill();
            self.child.wait().is_ok()
        }
    }
    /// On Windows the browser is what runs in the job. The launcher says nothing about it: it can hand the browser to a
    /// child and exit 0, and it can be reported as running long after the last process has left the job.
    pub(crate) fn alive(&mut self) -> bool {
        #[cfg(windows)]
        {
            self.job.active_process_count().is_ok_and(|n| n > 0)
        }
        #[cfg(not(windows))]
        {
            self.child.try_wait().ok().flatten().is_none()
        }
    }
    /// Waits as long as the caller permits.
    pub(crate) async fn endpoint(&mut self, profile: &Path) -> Result<String> {
        loop {
            if !self.alive() {
                let log = std::fs::read_to_string(profile.join(browser::LOG)).unwrap_or_default();
                return Err(format!(
                    "Browser exited before DevToolsActivePort was written (profile may be in use): {}",
                    crate::output_limit::first_chars(&log, 2000)
                ));
            }
            if let Some(endpoint) = browser::endpoint(profile) {
                return Ok(endpoint);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}
impl Drop for LocalProcess {
    fn drop(&mut self) {
        // The launcher can take longer to go. Only the next browser on its profile has to wait for that, not this thread,
        // which serves the browser calls of every session.
        let deadline = Instant::now() + Duration::from_secs(2);
        #[cfg(windows)]
        {
            let _ = self.job.terminate(1);
            self.job.wait_until_empty_deadline(deadline);
        }
        #[cfg(not(windows))]
        let _ = self.child.kill();
        let _ = crate::process_tree::bounded_wait_child(&mut self.child, deadline);
    }
}

use harness_process::keeper::{KeeperProcesses, ProcessOutput, ProcessStatus, SpawnProcess};

/// Edge signs a new profile in with the account of Windows (msImplicitSignin), and the sync then brings the passwords
/// and extensions of the user, a wallet for example. The browser of the tasks is to have none of them.
fn args(profile: &Path, headed: bool) -> Vec<String> {
    let mut args = vec![format!("--user-data-dir={}", profile.display())];
    args.extend(
        [
            "--remote-debugging-port=0",
            "--remote-debugging-address=127.0.0.1",
            "--disable-sync",
            "--disable-background-networking",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-background-mode",
            "--disable-features=msEdgeSidebarV2,msImplicitSignin",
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
    Keeper { keeper: Arc<dyn KeeperProcesses>, id: String, pid: u32, endpoint: String, stopped: bool },
}
impl Process {
    fn from_status(keeper: Arc<dyn KeeperProcesses>, id: String, s: ProcessStatus) -> Result<Self> {
        if !s.running {
            return Err("keeper browser process is not running".into());
        }
        let endpoint = s.endpoint.ok_or("keeper browser has no DevTools endpoint")?;
        Ok(Self::Keeper { keeper, id, pid: s.pid, endpoint, stopped: false })
    }
    pub(crate) async fn spawn(profile: &Path, headed: bool, keeper: Option<Arc<dyn KeeperProcesses>>) -> Result<Self> {
        let Some(keeper) = keeper else {
            return LocalProcess::spawn(profile, headed).await.map(Self::Local);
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
                output: ProcessOutput::Browser { profile: profile.to_owned() },
                windows_raw_arg: None,
            })
            .map_err(|e| e.to_string())?;
        Self::from_status(keeper, id, status)
    }
    pub(crate) fn reconnect(keeper: Arc<dyn KeeperProcesses>, pid: u32) -> Result<Self> {
        let id = "browser".to_string();
        let status = keeper.status(&id).map_err(|e| e.to_string())?;
        if status.pid != pid {
            return Err("keeper browser PID changed; cannot restore tabs".into());
        }
        Self::from_status(keeper, id, status)
    }
    pub(crate) fn keeper(&self) -> Option<Arc<dyn KeeperProcesses>> {
        match self {
            Self::Keeper { keeper, .. } => Some(keeper.clone()),
            Self::Local(_) => None,
        }
    }
    pub(crate) fn pid(&self) -> u32 {
        match self {
            Self::Local(p) => p.pid(),
            Self::Keeper { pid, .. } => *pid,
        }
    }
    pub(crate) fn alive(&mut self) -> bool {
        match self {
            Self::Local(p) => p.alive(),
            Self::Keeper { keeper, id, .. } => keeper.status(id).is_ok_and(|s| s.running),
        }
    }
    /// A user can close the last headed window. Forget only a confirmed exited keeper
    /// entry so the next tool call can launch it again on the same profile.
    pub(crate) fn exited(&mut self) -> bool {
        match self {
            Self::Local(p) => !p.alive(),
            Self::Keeper { keeper, id, .. } => keeper.status(id).is_ok_and(|s| !s.running) && keeper.forget(id).is_ok(),
        }
    }
    pub(crate) fn terminate(&mut self) -> bool {
        match self {
            Self::Local(p) => p.terminate(),
            Self::Keeper { keeper, id, stopped, .. } => {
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
    pub(crate) async fn endpoint(&mut self, profile: &Path) -> Result<String> {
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
    use super::super::{BrowserService, Limits, LIMITS};
    use super::*;
    use serde_json::json;

    #[test]
    fn the_browser_gets_neither_the_account_nor_the_extensions_of_the_user() {
        for headed in [false, true] {
            let args = args(Path::new("profile"), headed);
            let off = args.iter().find_map(|arg| arg.strip_prefix("--disable-features=")).unwrap();
            assert!(off.split(',').any(|feature| feature == "msImplicitSignin"), "{off}");
            assert!(args.iter().any(|arg| arg == "--disable-sync"), "{args:?}");
        }
    }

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

    /// A browser on its way out still holds the lock file open.
    #[cfg(windows)]
    fn lock(profile: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let mut open = std::fs::File::options();
        open.write(true).create(true).truncate(true).share_mode(FILE_SHARE_READ);
        open.open(profile.join("lockfile")).unwrap()
    }

    #[cfg(windows)]
    #[tokio::test(start_paused = true)]
    async fn a_new_browser_waits_for_the_one_ended_here_but_not_for_that_of_somebody_else() {
        let profile = tempfile::tempdir().unwrap();
        let ready = || tokio::time::timeout(Duration::from_secs(60), wait_for_profile(profile.path()));

        let foreign = lock(profile.path());
        assert!(ready().await.is_ok(), "the start goes on, and the browser reports that its profile is in use");
        drop(foreign);
        assert!(ready().await.is_ok());

        let own = lock(profile.path());
        assert!(ready().await.is_err(), "a browser started now would exit at once");
        drop(own);
        assert!(ready().await.is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn a_start_that_takes_too_long_says_that_nothing_was_done() {
        let profile = tempfile::tempdir().unwrap();
        tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(wait_for_profile(profile.path()));
        let _browser_that_does_not_go = lock(profile.path());
        let limits = Limits { start: Duration::from_secs(1), ..LIMITS };
        let service = BrowserService::make(profile.path().to_owned(), Duration::from_secs(60), None, limits);
        let open = json!({"steps": [{"action": "open", "url": "about:blank"}]});
        let result = service.session(true).call(open, None, None).unwrap();
        assert_eq!(result["completed"], json!([]));
        let error = result["error"].as_str().unwrap();
        assert!(error.contains("did not start within 1 s, so no step was done"), "{error}");
    }

    /// Under load Windows reports the launcher as running for half a minute after the last process has left the job.
    #[cfg(windows)]
    #[test]
    fn a_launcher_that_is_slow_to_go_is_neither_a_live_browser_nor_waited_for() {
        let elsewhere = crate::JobObject::new().unwrap();
        let mut launcher = harness_process::command("ping");
        launcher.args(["-n", "120", "127.0.0.1"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let child = crate::process_tree::spawn_in_job(&mut launcher, &elsewhere).unwrap();
        let mut browser = LocalProcess { child, job: crate::JobObject::new().unwrap() };
        assert!(!browser.alive(), "the browser is what runs in the job");

        let (done, dropped) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(browser);
            let _ = done.send(());
        });
        assert!(dropped.recv_timeout(Duration::from_secs(30)).is_ok(), "the thread of all browser calls is stuck");
        assert_ne!(elsewhere.active_process_count().unwrap(), 0, "the launcher was still there");
    }
}
