//! Which process a number means. The system gives the number of an ended process to another one.

use std::io;

/// When the process `pid` started, as text that does not change while it runs. `None` when there is no such process.
///
/// On Windows it is the creation time in units of 100 ns since 1601. scripts/deploy.ps1 writes the same value.
#[cfg(windows)]
pub fn process_start(pid: u32) -> io::Result<Option<String>> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, FILETIME},
        System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    let mut times = [FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 }; 4];
    let [start, exit, kernel, user] = &mut times;
    // SAFETY: the handle is checked before it is used and closed once, and each time is written to memory of its own.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) { Ok(None) } else { Err(error) };
        }
        let known = GetProcessTimes(handle, start, exit, kernel, user);
        let error = io::Error::last_os_error();
        CloseHandle(handle);
        if known == 0 {
            return Err(error);
        }
    }
    // A process that ended keeps its number while somebody holds a handle to it.
    let ended = exit.dwLowDateTime != 0 || exit.dwHighDateTime != 0;
    let start = u64::from(start.dwHighDateTime) << 32 | u64::from(start.dwLowDateTime);
    Ok((!ended).then(|| start.to_string()))
}

/// When the process `pid` started, as text that does not change while it runs. `None` when there is no such process.
#[cfg(target_os = "linux")]
pub fn process_start(pid: u32) -> io::Result<Option<String>> {
    // It says ESRCH when the process ends between opening and reading.
    const NO_SUCH_PROCESS: i32 = 3;
    match std::fs::read(format!("/proc/{pid}/stat")) {
        Ok(stat) => Ok(start_ticks(&stat)),
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(NO_SUCH_PROCESS) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Field 22 of `/proc/PID/stat`. `None` for a process that has ended and that nobody has waited for yet.
#[cfg(target_os = "linux")]
fn start_ticks(stat: &[u8]) -> Option<String> {
    // Field 2 is the name of the program. It can hold spaces and brackets.
    let after_name = stat.iter().rposition(|byte| *byte == b')')? + 1;
    let mut fields = std::str::from_utf8(&stat[after_name..]).ok()?.split_whitespace();
    let state = fields.next()?;
    if matches!(state, "Z" | "X" | "x") {
        return None;
    }
    fields.nth(18).map(str::to_owned)
}

/// When the process `pid` started, as text that does not change while it runs. `None` when there is no such process.
#[cfg(not(any(windows, target_os = "linux")))]
pub fn process_start(pid: u32) -> io::Result<Option<String>> {
    let ps = crate::command("ps").env("LC_ALL", "C").args(["-o", "lstart=", "-p", &pid.to_string()]).output()?;
    let start = String::from_utf8_lossy(&ps.stdout).split_whitespace().collect::<Vec<_>>().join("_");
    Ok((ps.status.success() && !start.is_empty()).then_some(start))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_has_one_start_until_it_ends() {
        let own = process_start(std::process::id()).unwrap().expect("this process runs");
        assert_eq!(process_start(std::process::id()).unwrap(), Some(own.clone()));
        // The deploy script works this number out by itself, and the two are compared.
        #[cfg(windows)]
        {
            use std::time::{Duration, UNIX_EPOCH};
            let from_1601 = UNIX_EPOCH.elapsed().unwrap() + Duration::from_secs(11_644_473_600);
            let age = (from_1601.as_nanos() / 100).checked_sub(own.parse().unwrap()).expect("a time that has passed");
            assert!(age < 24 * 3600 * 10_000_000, "{own}");
        }

        let mut child = crate::command(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        child.wait().unwrap();
        assert_eq!(process_start(child.id()).unwrap(), None);
    }

    #[test]
    fn only_a_process_that_does_not_exist_has_no_start() {
        assert_eq!(process_start(u32::MAX).unwrap(), None);
        // It always runs, but not every user may ask about it.
        let first = if cfg!(windows) { 4 } else { 1 };
        assert_ne!(process_start(first).ok(), Some(None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_start_is_found_behind_any_program_name() {
        let rest = "S 1 7 7 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 90210 0 0";
        assert_eq!(start_ticks(format!("7 (a) b (c) {rest}").as_bytes()).as_deref(), Some("90210"));
        assert_eq!(start_ticks(format!("7 (a) {}", rest.replace('S', "Z")).as_bytes()), None);
        assert_eq!(start_ticks(b"7 (a) S 1"), None);
    }
}
