//! Shared process supervision primitives: tree termination with a deadline,
//! bounded child reaping, persistent-log trimming and self-healing registry loads.
//! Callers (daemon, MCP stdio servers, background-job registries) own their state;
//! this module only holds the parts they previously each re-implemented.

use crate::windows_process::{bounded_wait_child, terminate_process_tree_toolhelp, JobObject};
use std::{
    io,
    path::Path,
    process::Child,
    time::Instant,
};

/// Terminate the whole tree rooted at `root_pid`: through its Job Object / process group when
/// there is one, otherwise by walking the tree while the caller still holds the root handle.
/// Returns false when the tree did not disappear before `deadline`.
pub(crate) fn terminate_tree(job: Option<&JobObject>, root_pid: u32, exit_code: u32, deadline: Instant) -> bool {
    match job {
        Some(job) => {
            let _ = job.terminate(exit_code);
            job.wait_until_empty_deadline(deadline)
        }
        None => terminate_process_tree_toolhelp(root_pid, exit_code, deadline),
    }
}

/// Kill the root child and reap it without ever blocking past `deadline`.
/// Returns false when the child was still not reaped (caller may hand it to a reaper thread).
pub(crate) fn kill_child_bounded(child: &mut Child, deadline: Instant) -> bool {
    let _ = child.kill();
    bounded_wait_child(child, deadline).is_some()
}

/// Keep only the last `keep` bytes of a log that grew beyond `limit`.
#[cfg(any(windows, target_os = "linux"))]
pub(crate) fn trim_log_tail(path: &Path, limit: u64, keep: usize) -> io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    debug_assert!(keep as u64 <= limit);
    if std::fs::metadata(path)?.len() <= limit {
        return Ok(());
    }
    let mut file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
    let mut tail = vec![0; keep];
    file.seek(SeekFrom::End(-(keep as i64)))?;
    file.read_exact(&mut tail)?;
    file.rewind()?;
    file.write_all(&tail)?;
    file.set_len(keep as u64)
}

/// Load a JSON registry. A missing file is empty. A file that cannot be parsed would otherwise
/// block every later registration, so it is moved aside (kept for inspection) and the registry
/// starts empty.
pub(crate) fn load_records<R: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Vec<R>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    match serde_json::from_slice(&bytes) {
        Ok(records) => Ok(records),
        Err(error) => {
            let mut aside = path.as_os_str().to_owned();
            aside.push(".corrupt");
            eprintln!("[process-guard] unreadable registry {}: {error}; moved aside", path.display());
            std::fs::rename(path, aside)?;
            Ok(Vec::new())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{process::{Command, Stdio}, time::Duration};

    fn shell(script_win: &str, script_unix: &str) -> Command {
        let mut cmd;
        #[cfg(windows)]
        {
            cmd = harness_process::command("cmd.exe");
            let _ = script_unix;
            cmd.args(["/d", "/c", script_win]);
        }
        #[cfg(not(windows))]
        {
            let _ = script_win;
            cmd = Command::new("sh");
            cmd.args(["-c", script_unix]);
        }
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        cmd
    }

    #[test]
    fn supervised_child_exit_is_detected() {
        let job = JobObject::new().unwrap();
        let mut child = crate::spawn_in_job(&mut shell("exit 3", "exit 3"), &job).unwrap();
        let status = bounded_wait_child(&mut child, Instant::now() + Duration::from_secs(10)).expect("exit detected");
        assert_eq!(status.code(), Some(3));
    }

    #[test]
    fn terminating_the_tree_also_ends_grandchildren() {
        let job = JobObject::new().unwrap();
        let mut child = crate::spawn_in_job(
            &mut shell(
                "start /b ping.exe -n 60 127.0.0.1 >nul & ping.exe -n 60 127.0.0.1 >nul",
                "sleep 60 & sleep 60",
            ),
            &job,
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert!(!job.wait_until_empty(Duration::from_millis(50)), "tree should still be running");
        let deadline = Instant::now() + Duration::from_secs(10);
        assert!(terminate_tree(Some(&job), child.id(), 1, deadline));
        assert!(job.wait_until_empty(Duration::from_secs(5)), "grandchildren must end with the root");
        assert!(kill_child_bounded(&mut child, deadline));
    }

    #[test]
    fn corrupt_registry_is_moved_aside_and_restarts_empty() {
        let dir = std::env::temp_dir().join(format!("minar-guard-{}-{}", std::process::id(), line!()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("jobs.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let records: Vec<u32> = load_records(&path).unwrap();
        assert!(records.is_empty());
        assert!(!path.exists());
        assert_eq!(std::fs::read(dir.join("jobs.json.corrupt")).unwrap(), b"{ not json");
        std::fs::write(&path, b"[1,2]").unwrap();
        assert_eq!(load_records::<u32>(&path).unwrap(), vec![1, 2]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn oversized_log_is_trimmed_to_its_tail() {
        let dir = std::env::temp_dir().join(format!("minar-guard-{}-{}", std::process::id(), line!()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("d.log");
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        trim_log_tail(&path, 2000, 100).unwrap();
        assert_eq!(std::fs::read(&path).unwrap().len(), 1000, "under the limit is untouched");
        trim_log_tail(&path, 500, 100).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), data[900..]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
