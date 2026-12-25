//! Finds the browser of the system and ends it with all of its processes. It never uses the normal profile of the user.
use super::Result;
use harness_process::browser;
use std::{
    collections::BTreeSet,
    ffi::OsString,
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

fn executable() -> Result<PathBuf> {
    launcher(|name| std::env::var_os(name))
}

/// $HARNESS_BROWSER, else the first installed browser that can be used here. `var` is the environment.
fn launcher(var: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
    if let Some(chosen) = var("HARNESS_BROWSER").filter(|path| !path.is_empty()).map(PathBuf::from) {
        if is_launcher(&chosen) {
            return Ok(chosen);
        }
        return Err(format!("HARNESS_BROWSER names no program: {}", chosen.display()));
    }
    let mut snap = None;
    for launcher in candidates(var).into_iter().filter(|path| is_launcher(path)) {
        if !is_snap(&launcher) {
            return Ok(launcher);
        }
        snap.get_or_insert(launcher);
    }
    Err(snap.map_or("No Edge, Chrome or Chromium found (HARNESS_BROWSER can name one)".into(), |snap| {
        format!(
            "{} is a snap, which cannot use a profile in a hidden directory such as ~/.harness. Install Edge or Chrome \
             from a package of its own, or name another browser in HARNESS_BROWSER",
            snap.display()
        )
    }))
}

/// Where a browser can be installed, the preferred one first.
fn candidates(var: impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let in_each = |dirs: Vec<PathBuf>, programs: &[&str]| -> Vec<PathBuf> {
        programs.iter().flat_map(|program| dirs.iter().map(move |dir| dir.join(program))).collect()
    };
    if cfg!(windows) {
        let dirs = ["PROGRAMFILES(X86)", "PROGRAMFILES", "LOCALAPPDATA"].into_iter().filter_map(var).map(PathBuf::from);
        return in_each(
            dirs.collect(),
            &["Microsoft/Edge/Application/msedge.exe", "Google/Chrome/Application/chrome.exe"],
        );
    }
    // Empty and relative entries would mean the working directory of the server.
    let path = var("PATH").unwrap_or_default();
    let mut found = in_each(
        std::env::split_paths(&path).filter(|dir| dir.is_absolute()).collect(),
        &[
            "microsoft-edge",
            "microsoft-edge-stable",
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
        ],
    );
    if cfg!(target_os = "macos") {
        let homes = [Some("/".into()), harness_process::user_home_in(var)];
        found.extend(in_each(
            homes.into_iter().flatten().map(|home: PathBuf| home.join("Applications")).collect(),
            &[
                "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
                "Google Chrome.app/Contents/MacOS/Google Chrome",
                "Chromium.app/Contents/MacOS/Chromium",
            ],
        ));
    }
    found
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

/// The programs in /snap/bin are links to snap itself. On Ubuntu chromium-browser is a script that calls one of them.
fn is_snap(launcher: &Path) -> bool {
    use std::io::Read;
    if launcher.canonicalize().is_ok_and(|program| program.ends_with("bin/snap")) {
        return true;
    }
    let mut start = Vec::new();
    let read = std::fs::File::open(launcher).and_then(|file| file.take(4096).read_to_end(&mut start));
    read.is_ok() && start.starts_with(b"#!") && String::from_utf8_lossy(&start).contains("/snap/bin/")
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
    job: crate::JobObject,
}
impl LocalProcess {
    pub(crate) async fn spawn(profile: &Path, headed: bool) -> Result<Self> {
        let launcher = executable()?;
        wait_for_profile(profile).await;
        Self::start(&launcher, profile, headed)
    }
    fn start(launcher: &Path, profile: &Path, headed: bool) -> Result<Self> {
        let log = browser::prepare(profile).map_err(|e| e.to_string())?;
        let mut cmd = harness_process::command(launcher);
        cmd.args(args(profile, headed)).stdin(Stdio::null()).stdout(Stdio::null()).stderr(log);
        #[cfg(target_os = "linux")]
        end_with_this_thread(&mut cmd);
        let job = crate::JobObject::new().map_err(|e| e.to_string())?;
        let child = crate::process_tree::spawn_in_job(&mut cmd, &job).map_err(|e| e.to_string())?;
        Ok(Self { child, job })
    }
    pub(crate) fn pid(&self) -> u32 {
        self.child.id()
    }
    pub(crate) fn terminate(&mut self) -> bool {
        let _ = self.job.terminate(1);
        self.job.wait_until_empty(Duration::from_secs(2))
    }
    /// The browser is what runs in the job. The launcher says nothing about it: it can hand the browser to a child and
    /// exit 0, and Windows can report it as running long after the last process has left the job.
    pub(crate) fn alive(&self) -> bool {
        self.job.active_process_count().is_ok_and(|n| n > 0)
    }
    /// Waits as long as the caller permits.
    pub(crate) async fn endpoint(&mut self, profile: &Path) -> Result<String> {
        loop {
            if !self.alive() {
                let log = std::fs::read_to_string(profile.join(browser::LOG)).unwrap_or_default();
                let why = if log.contains("--no-sandbox") {
                    "The browser cannot start its sandbox, which it never can as root: run the server as an ordinary user"
                } else {
                    "Browser exited before DevToolsActivePort was written (profile may be in use)"
                };
                return Err(format!("{why}: {}", crate::output_limit::first_chars(&log, 2000)));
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
        let _ = self.job.terminate(1);
        self.job.wait_until_empty_deadline(deadline);
        let _ = crate::process_tree::bounded_wait_child(&mut self.child, deadline);
    }
}

/// The browser would keep its profile locked after a server that was killed. Its job sees to that on Windows, the
/// system does it here: the browser ends with the thread that has started it, which serves all browser calls.
#[cfg(target_os = "linux")]
fn end_with_this_thread(cmd: &mut std::process::Command) {
    use rustix::process::{getppid, set_parent_process_death_signal, Pid, Signal};
    use std::os::unix::process::CommandExt;
    let server = Pid::from_raw(std::process::id() as i32);
    // SAFETY: only system calls, and nothing is allocated.
    unsafe {
        cmd.pre_exec(move || {
            set_parent_process_death_signal(Some(Signal::KILL))?;
            // The server may have ended just before.
            if getppid() == server {
                Ok(())
            } else {
                Err(rustix::io::Errno::SRCH.into())
            }
        });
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
            // No task asked for components and preinstalled extensions. With a new profile the browser fetches them at
            // once, and it leaves the packages in the temp directory when it is ended meanwhile.
            "--disable-component-update",
            "--disable-default-apps",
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
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn the_browser_gets_neither_the_account_nor_the_extensions_of_the_user() {
        for headed in [false, true] {
            let args = args(Path::new("profile"), headed);
            let off = args.iter().find_map(|arg| arg.strip_prefix("--disable-features=")).unwrap();
            assert!(off.split(',').any(|feature| feature == "msImplicitSignin"), "{off}");
            assert!(args.iter().any(|arg| arg == "--disable-sync"), "{args:?}");
        }
    }

    fn install(program: &Path, content: &str) {
        std::fs::create_dir_all(program.parent().unwrap()).unwrap();
        std::fs::write(program, content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    /// What is started in this environment.
    fn found(vars: &[(&str, &OsStr)]) -> Result<PathBuf> {
        launcher(|name| vars.iter().find(|(key, _)| *key == name).map(|(_, value)| (*value).to_owned()))
    }

    #[test]
    fn a_browser_that_the_user_names_is_taken_or_the_error_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let (var, program) = match cfg!(windows) {
            true => ("PROGRAMFILES", "Microsoft/Edge/Application/msedge.exe"),
            false => ("PATH", "microsoft-edge"),
        };
        let (installed, mine) = (dir.path().join(program), dir.path().join("mine"));
        install(&installed, "");
        let named = |name: &Path| found(&[(var, dir.path().as_os_str()), ("HARNESS_BROWSER", name.as_os_str())]);

        let error = named(&mine).unwrap_err();
        assert!(error.contains("HARNESS_BROWSER") && error.contains(&*mine.to_string_lossy()), "{error}");
        install(&mine, "");
        assert_eq!(named(&mine), Ok(mine));
        assert_eq!(named(Path::new("")), Ok(installed), "an empty variable is none");
    }

    #[cfg(windows)]
    #[test]
    fn edge_is_preferred_wherever_it_is_installed() {
        let (system, user) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let chrome = system.path().join("Google/Chrome/Application/chrome.exe");
        let edge = user.path().join("Microsoft/Edge/Application/msedge.exe");
        let installed =
            || found(&[("PROGRAMFILES", system.path().as_os_str()), ("LOCALAPPDATA", user.path().as_os_str())]);
        assert!(installed().unwrap_err().contains("HARNESS_BROWSER"), "the way out is named");
        install(&chrome, "");
        assert_eq!(installed(), Ok(chrome));
        install(&edge, "");
        assert_eq!(installed(), Ok(edge));
    }

    #[cfg(unix)]
    #[test]
    fn launchers_on_the_path_that_cannot_be_used_do_not_hide_one_that_can() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        install(&at("blocked/chromium"), "");
        std::fs::set_permissions(at("blocked/chromium"), std::fs::Permissions::from_mode(0o600)).unwrap();
        install(&at("usr/bin/snap"), "");
        std::fs::create_dir_all(at("snap/bin")).unwrap();
        symlink(at("usr/bin/snap"), at("snap/bin/chromium")).unwrap();
        install(&at("ubuntu/chromium-browser"), "#!/bin/sh\nexec /snap/bin/chromium \"$@\"\n");
        let here = std::env::current_dir().unwrap();
        let relative = tempfile::tempdir_in(&here).unwrap();
        install(&relative.path().join("chromium"), "");

        let on_path = |dirs: &[PathBuf]| found(&[("PATH", &std::env::join_paths(dirs).unwrap())]);
        let mut dirs = vec![at("blocked"), relative.path().strip_prefix(&here).unwrap().to_owned(), at("none")];
        if cfg!(not(target_os = "macos")) {
            assert!(on_path(&dirs).unwrap_err().contains("No Edge, Chrome or Chromium found"));
            for snap in ["snap/bin/chromium", "ubuntu/chromium-browser"] {
                let error = on_path(&[at(snap).parent().unwrap().to_owned()]).unwrap_err();
                assert!(error.contains(&format!("{} is a snap", at(snap).display())), "{error}");
            }
        }
        // Distributions link the name on the path to the program.
        install(&at("lib/chromium"), "#!/bin/sh\n");
        std::fs::create_dir_all(at("bin")).unwrap();
        symlink(at("lib/chromium"), at("bin/chromium-browser")).unwrap();
        dirs.extend([at("snap/bin"), at("ubuntu"), at("bin")]);
        assert_eq!(on_path(&dirs), Ok(at("bin/chromium-browser")));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn applications_of_the_user_count_as_well() {
        let of_the_user = candidates(|name| (name == "HOME").then(|| "/Users/u".into()));
        assert!(of_the_user.contains(&"/Users/u/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".into()));
    }

    /// A browser that is a shell script. Another process writes it: the tests of this program start processes all the
    /// time, and no system starts a program that one of them still has open for writing.
    #[cfg(unix)]
    fn script(dir: &tempfile::TempDir, lines: &str) -> (PathBuf, PathBuf) {
        let path = dir.path().join("browser");
        let mut write = std::process::Command::new("sh");
        write.args(["-c", "printf '#!/bin/sh\\n%s\\n' \"$1\" > \"$2\" && chmod 700 \"$2\"", "sh", lines]).arg(&path);
        assert!(write.status().unwrap().success());
        (path, dir.path().join("profile"))
    }

    #[cfg(unix)]
    fn until(done: impl Fn() -> bool) {
        let limit = Instant::now() + Duration::from_secs(60);
        while !done() {
            assert!(Instant::now() < limit, "this never happens");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_browser_that_a_script_starts_ends_with_all_of_its_processes() {
        use crate::process_tree::is_process_alive;
        for then in ["wait", "exit 0"] {
            let dir = tempfile::tempdir().unwrap();
            let (launcher, profile) = script(&dir, &format!("sleep 600 & echo $! > \"$0.pid\"\n{then}"));
            let mut browser = LocalProcess::start(&launcher, &profile, false).unwrap();
            let pid = || std::fs::read_to_string(dir.path().join("browser.pid")).ok()?.trim().parse::<u32>().ok();
            until(|| pid().is_some());
            let child = pid().unwrap();
            until(|| then == "wait" || !is_process_alive(browser.pid()));
            assert!(browser.alive(), "{then}: the browser runs, whatever the script does");
            assert!(browser.terminate());
            assert!(!browser.alive() && !is_process_alive(child), "{then}: a part of the browser is left");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_browser_ends_with_a_server_that_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let (launcher, profile) = script(&dir, "exec sleep 600");
        let server = std::thread::spawn(move || {
            let browser = LocalProcess::start(&launcher, &profile, false).unwrap();
            let pid = browser.pid();
            assert!(browser.alive());
            std::mem::forget(browser);
            pid
        });
        let pid = server.join().unwrap();
        until(|| !crate::process_tree::is_process_alive(pid));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_browser_without_a_sandbox_says_who_has_to_start_it() {
        let dir = tempfile::tempdir().unwrap();
        let words = "Running as root without --no-sandbox is not supported.";
        let (launcher, profile) = script(&dir, &format!("echo '{words}' >&2; exit 1"));
        let mut browser = LocalProcess::start(&launcher, &profile, false).unwrap();
        let error = browser.endpoint(&profile).await.unwrap_err();
        assert!(error.contains("run the server as an ordinary user") && error.contains(words), "{error}");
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
        use super::super::{BrowserService, Limits, LIMITS};
        use serde_json::json;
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
        let browser = LocalProcess { child, job: crate::JobObject::new().unwrap() };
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
