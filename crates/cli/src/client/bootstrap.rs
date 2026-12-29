//! Starts the default local server when none runs. It goes on without this terminal. A port that is in use is left alone.
use super::{auth, Error, Result};
use harness_process::process_start;
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::{Child, Stdio},
    time::{Duration, Instant},
};
use tokio::net::TcpStream;

// The stable gate serializes publication, stale recovery and owner-only cleanup.
// Its OS handle is released even when the owner is killed. Never unlink the gate.
struct Lock {
    path: PathBuf,
    owner: String,
    _gate: fs::File,
}
impl Drop for Lock {
    fn drop(&mut self) {
        if fs::read_to_string(&self.path).is_ok_and(|owner| owner == self.owner) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn try_start_lock(path: &Path) -> io::Result<Option<Lock>> {
    use io::{ErrorKind, Write};
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    let gate = match options.open(path.with_extension("lock.guard")) {
        Ok(file) => file,
        #[cfg(windows)]
        Err(err) if err.raw_os_error() == Some(32) => return Ok(None),
        Err(err) => return Err(err),
    };
    #[cfg(not(windows))]
    match gate.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(None),
        Err(fs::TryLockError::Error(err)) => return Err(err),
    }
    match fs::read_to_string(path) {
        Ok(raw) => {
            let fields = raw.split_whitespace().collect::<Vec<_>>();
            let active = match fields.as_slice() {
                ["v1", "cli" | "deploy", pid, start] => {
                    pid.parse::<u32>().ok().map(process_start).transpose()?.flatten().as_deref() == Some(*start)
                }
                ["deploy", pid] => pid.parse::<u32>().ok().map(process_start).transpose()?.flatten().is_some(),
                // Old CLIs create an empty marker; give their startup time to finish.
                _ => fs::metadata(path)?.modified()?.elapsed().unwrap_or_default() < Duration::from_secs(60),
            };
            if active {
                return Ok(None);
            }
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let pid = std::process::id();
    let start = process_start(pid)?.ok_or_else(|| io::Error::other("Cannot identify startup lock owner"))?;
    let owner = format!("v1 cli {pid} {start}");
    let mut file = match fs::OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::AlreadyExists => return Ok(None),
        Err(err) => return Err(err),
    };
    if let Err(err) = file.write_all(owner.as_bytes()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(err);
    }
    Ok(Some(Lock { path: path.to_owned(), owner, _gate: gate }))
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
    if tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(("127.0.0.1", port)))
        .await
        .is_ok_and(|r| r.is_ok())
    {
        return Ok(());
    }
    let home = std::path::absolute(crate::paths::harness_home()?)?;
    fs::create_dir_all(home.join("logs"))?;
    let lock_path = home.join(format!("cli-start-{port}.lock"));
    let mut child = None;
    let mut guard = None;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|_| Error::client("HTTP initialization failed"))?;
    let deadline = Instant::now() + Duration::from_secs(60);
    while !answers(&client, port).await {
        if guard.is_none() {
            if let Some(lock) = try_start_lock(&lock_path)? {
                guard = Some(lock);
                // A concurrent client may have finished while we acquired the start lock.
                if TcpStream::connect(("127.0.0.1", port)).await.is_err() {
                    child = Some(start_server(&home, port)?);
                }
            }
        }
        if child.as_mut().is_some_and(|p| p.try_wait().ok().flatten().is_some()) {
            let log = home.join("logs/cli-serve.err");
            return Err(Error::client(format!("The local server ended at once. The reason is in {}", log.display())));
        }
        if Instant::now() >= deadline {
            return Err(Error::client(format!(
                "The local server did not answer within a minute. See {}. When no server is starting, delete {}",
                home.join("logs/cli-serve.err").display(),
                lock_path.display()
            )));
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

/// Whether a Harness server that this client can talk to is ready on `port`.
async fn answers(client: &reqwest::Client, port: u16) -> bool {
    let Ok(response) = client.get(format!("http://127.0.0.1:{port}/healthz")).send().await else { return false };
    if !response.status().is_success() {
        return false;
    }
    let Ok(body) = response.text().await else { return false };
    serde_json::from_str::<serde_json::Value>(&body).is_ok_and(|v| v["ok"] == true && v["protocol_major"] == 1)
}

/// Start the server that belongs to `port`: the release that was deployed there with the arguments it was deployed with,
/// which include its LAN address, else this program.
fn start_server(home: &Path, port: u16) -> Result<Child> {
    let deployed = deployed_launch(home, port);
    let (exe, args, folder) = match &deployed {
        Some(launch) => (launch.exe.clone(), launch.args.clone(), launch.working_dir.as_deref()),
        None => (std::env::current_exe()?, vec!["serve".into(), "--no-open".into()], None),
    };
    let mut command = harness_process::command(&exe);
    command
        .args(args)
        // Not the folder the user is in: it cannot be removed while the server uses it.
        .current_dir(folder.unwrap_or(home))
        .stdin(Stdio::null())
        .stdout(open_log(&home.join("logs/cli-serve.out"))?)
        .stderr(open_log(&home.join("logs/cli-serve.err"))?);
    if std::env::var_os("HARNESS_HOME").is_some() {
        // A relative one would mean another folder there.
        command.env("HARNESS_HOME", home);
    }
    #[cfg(windows)]
    {
        harness_process::set_windows_flags(&mut command, harness_process::CREATE_NEW_PROCESS_GROUP);
        keep_own_streams();
    }
    // A session of its own: the terminal can close without ending the server.
    #[cfg(unix)]
    // SAFETY: between fork and exec the child calls only setsid, which is safe there.
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| if libc::setsid() == -1 { Err(io::Error::last_os_error()) } else { Ok(()) });
    }
    let process = command.spawn()?;
    fs::write(home.join(format!("logs/cli-serve-{port}.pid")), process.id().to_string())?;
    eprintln!(
        "Starting local Harness{} (PID {}); logs: {}",
        deployed.map(|_| format!(" from deployed release {}", exe.display())).unwrap_or_default(),
        process.id(),
        home.join("logs/cli-serve.err").display()
    );
    Ok(process)
}

/// Windows gives a new process every handle that may be inherited, also the streams of this program. In the server a
/// pipe among them would stay open, and `harness sessions | more` would not end before the server does.
#[cfg(windows)]
fn keep_own_streams() {
    use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    for stream in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: changes a flag of a handle of this process. Without such a stream the call fails, which is fine.
        unsafe { SetHandleInformation(GetStdHandle(stream), HANDLE_FLAG_INHERIT, 0) };
    }
}

/// Open a log of the server for appending. One that has grown large is kept beside it as `.old`.
fn open_log(path: &Path) -> io::Result<fs::File> {
    const LARGE: u64 = 10 * 1024 * 1024;
    if fs::metadata(path).is_ok_and(|log| log.len() > LARGE) {
        let mut old = path.as_os_str().to_owned();
        old.push(".old");
        // A server on another port may still write to it. Then it grows on.
        let _ = fs::rename(path, old);
    }
    fs::OpenOptions::new().create(true).append(true).open(path)
}

/// The release that was deployed for a port, from `<home>/deploy-state-<port>.json`.
#[derive(Debug, PartialEq)]
struct DeployedLaunch {
    exe: PathBuf,
    args: Vec<String>,
    working_dir: Option<PathBuf>,
}

/// `None` when there is no usable record or its program is gone.
fn deployed_launch(home: &Path, port: u16) -> Option<DeployedLaunch> {
    let raw = fs::read_to_string(home.join(format!("deploy-state-{port}.json"))).ok()?;
    let v: serde_json::Value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()?;
    let cur = &v["current"];
    let exe = PathBuf::from(cur["exe"].as_str()?);
    let args = match cur["args"].as_array() {
        Some(args) => args.iter().map(|arg| arg.as_str().map(str::to_owned)).collect::<Option<Vec<_>>>()?,
        // Records of deploy.ps1 and of older releases hold one command line.
        None => split_command_line(cur["arguments"].as_str()?),
    };
    if !exe.is_file() || !args.iter().any(|arg| arg == "serve") {
        return None;
    }
    let working_dir = cur["working_dir"].as_str().map(PathBuf::from).filter(|p| p.is_dir());
    Some(DeployedLaunch { exe, args, working_dir })
}

/// The arguments of a command line in which a value with spaces stands in double quotes. A path never holds a quote.
fn split_command_line(line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut arg: Option<String> = None;
    let mut quoted = false;
    for c in line.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                arg.get_or_insert_default();
            }
            c if c.is_whitespace() && !quoted => args.extend(arg.take()),
            c => arg.get_or_insert_default().push(c),
        }
    }
    args.extend(arg);
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lease_checks_pid_identity_and_releases_only_its_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cli-start-1234.lock");
        let pid = std::process::id();
        fs::write(&path, format!("v1 deploy {pid} stale-start")).unwrap();
        let lease = try_start_lock(&path).unwrap().unwrap();
        assert!(try_start_lock(&path).unwrap().is_none());
        let foreign = format!("v1 deploy {pid} {}", process_start(pid).unwrap().unwrap());
        fs::write(&path, &foreign).unwrap();
        drop(lease);
        assert_eq!(fs::read_to_string(&path).unwrap(), foreign);
        assert!(try_start_lock(&path).unwrap().is_none());
        fs::remove_file(&path).unwrap();
        drop(try_start_lock(&path).unwrap().unwrap());
        assert!(!path.exists());
    }

    #[test]
    fn deployed_launch_reads_state_and_falls_back() {
        let tmp = std::env::temp_dir().join(format!("harness-deploy-state-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        assert_eq!(deployed_launch(&tmp, 8787), None);
        let exe = tmp.join("harness.exe");
        let state = serde_json::json!({"current": {"exe": exe, "arguments": "serve --port 8787 --web-dist \"D:\\my web\\dist\"", "working_dir": tmp}});
        fs::write(tmp.join("deploy-state-8787.json"), format!("\u{feff}{state}")).unwrap();
        assert_eq!(deployed_launch(&tmp, 8787), None, "missing exe must fall back");
        fs::write(&exe, b"x").unwrap();
        let d = deployed_launch(&tmp, 8787).expect("state with existing exe");
        assert_eq!(d.exe, exe);
        assert_eq!(d.args, ["serve", "--port", "8787", "--web-dist", "D:\\my web\\dist"]);
        assert_eq!(d.working_dir.as_deref(), Some(tmp.as_path()));
        assert_eq!(deployed_launch(&tmp, 18791), None, "other ports unaffected");
        let state = serde_json::json!({"current": {"exe": exe, "arguments": "serve", "args": ["serve", "--web-dist", "/a \"b\""]}});
        fs::write(tmp.join("deploy-state-8787.json"), state.to_string()).unwrap();
        assert_eq!(deployed_launch(&tmp, 8787).unwrap().args, ["serve", "--web-dist", "/a \"b\""], "the list wins");
        fs::write(tmp.join("deploy-state-8787.json"), "not json").unwrap();
        assert_eq!(deployed_launch(&tmp, 8787), None);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_command_line_is_split_at_spaces_outside_quotes() {
        for (line, args) in [
            ("", &[][..]),
            ("  serve   --port 1 ", &["serve", "--port", "1"]),
            (r#"--web-dist "D:\a b\" --flag"#, &["--web-dist", r"D:\a b\", "--flag"]),
            (r#"--title "" x"#, &["--title", "", "x"]),
        ] {
            assert_eq!(split_command_line(line), args, "{line}");
        }
    }

    #[test]
    fn a_large_log_is_kept_beside_the_new_one() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("cli-serve.err");
        fs::write(&log, "short").unwrap();
        drop(open_log(&log).unwrap());
        assert_eq!(fs::read_to_string(&log).unwrap(), "short");
        fs::File::options().write(true).open(&log).unwrap().set_len(11 * 1024 * 1024).unwrap();
        drop(open_log(&log).unwrap());
        assert_eq!(fs::metadata(&log).unwrap().len(), 0);
        assert_eq!(fs::metadata(tmp.path().join("cli-serve.err.old")).unwrap().len(), 11 * 1024 * 1024);
    }

    #[test]
    fn local_hosts_only() {
        for u in ["http://127.0.0.1:8787", "http://localhost:8787", "http://[::1]:8787"] {
            assert!(auth::is_loopback(u));
        }
        for u in ["http://localhost.evil:8787", "http://192.168.1.1:8787"] {
            assert!(!auth::is_loopback(u));
        }
    }
}
