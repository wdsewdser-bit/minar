//! Processes found by their pid: the descendants of one, the time it was created, whether it still runs.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::Instant;

use windows_sys::Win32::Foundation::{
    CloseHandle, FALSE, HANDLE, INVALID_HANDLE_VALUE, STILL_ACTIVE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};

/// The processes below `root`, parents first, each with the handle that `open` gave for it. Windows hands the pid of a
/// process that is gone to a new one, so whoever is older than its parent is not its child.
fn process_tree<H>(
    root: u32,
    children: &HashMap<u32, Vec<u32>>,
    open: impl Fn(u32) -> Option<(H, u64)>,
) -> Vec<(u32, H)> {
    let Some((process, created)) = open(root) else { return Vec::new() };
    let mut tree = vec![(root, process)];
    let mut parents = VecDeque::from([(root, created)]);
    let mut seen = HashSet::from([root]);
    while let Some((parent, parent_created)) = parents.pop_front() {
        for &pid in children.get(&parent).into_iter().flatten() {
            if let Some((process, created)) = open(pid).filter(|(_, created)| *created >= parent_created) {
                if seen.insert(pid) {
                    tree.push((pid, process));
                    parents.push_back((pid, created));
                }
            }
        }
    }
    tree
}

/// The direct children of every process, by the pid of the parent.
fn children_by_parent() -> io::Result<HashMap<u32, Vec<u32>>> {
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw as _) };
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..unsafe { zeroed() } };
    let mut more = unsafe { Process32FirstW(snapshot.as_raw_handle() as HANDLE, &mut entry) };
    while more != 0 {
        children.entry(entry.th32ParentProcessID).or_default().push(entry.th32ProcessID);
        more = unsafe { Process32NextW(snapshot.as_raw_handle() as HANDLE, &mut entry) };
    }
    Ok(children)
}

/// Opens a process to end it, together with the time it was created. The pid stays its own while the handle is open.
fn open_to_end(pid: u32) -> Option<(OwnedHandle, u64)> {
    const RIGHTS: u32 = PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
    let raw = unsafe { OpenProcess(RIGHTS, FALSE, pid) };
    if raw.is_null() {
        return None;
    }
    let process = unsafe { OwnedHandle::from_raw_handle(raw as _) };
    let created = process_creation_time(process.as_raw_handle() as usize).ok()?;
    Some((process, created))
}

/// 降级路径：当嵌套 Job Object 加入失败时，使用 ToolHelp 进程快照按父进程 ID 递归收集并终止整棵进程树。
/// Degraded fallback: recursively collect and terminate root_pid + all descendants via ToolHelp snapshot.
pub fn terminate_process_tree_toolhelp(root_pid: u32, exit_code: u32, deadline: Instant) -> bool {
    if root_pid == 0 {
        return true;
    }
    let mut ended: Vec<OwnedHandle> = Vec::new();
    let mut seen: HashSet<u32> = HashSet::new();
    // Twice: a process may start another one while the first round goes on.
    for _round in 0..2 {
        let Ok(children) = children_by_parent() else { break };
        let mut news = false;
        for (pid, process) in process_tree(root_pid, &children, open_to_end).into_iter().rev() {
            if seen.insert(pid) {
                news = true;
                unsafe { TerminateProcess(process.as_raw_handle() as HANDLE, exit_code) };
                ended.push(process);
            }
        }
        if !news || Instant::now() >= deadline {
            break;
        }
    }
    let mut all_gone = true;
    for process in ended {
        let rem_ms = deadline.saturating_duration_since(Instant::now()).as_millis().min(u32::MAX as u128) as u32;
        all_gone &= unsafe { WaitForSingleObject(process.as_raw_handle() as HANDLE, rem_ms) } == WAIT_OBJECT_0;
    }
    all_gone && !is_process_alive(root_pid)
}

pub(crate) fn process_creation_time(raw: usize) -> io::Result<u64> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetProcessTimes;
    let mut created = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe { GetProcessTimes(raw as HANDLE, &mut created, &mut exit, &mut kernel, &mut user) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime))
}

/// 检查给定 Windows PID 当前是否仍在运行 / Check whether the given Windows PID is currently alive.
pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, FALSE, pid) };
    if handle.is_null() {
        return false;
    }
    let wait_res = unsafe { WaitForSingleObject(handle, 0) };
    let mut exit_code: u32 = 0;
    let got_code = unsafe { GetExitCodeProcess(handle, &mut exit_code) } != 0;
    unsafe {
        CloseHandle(handle);
    }
    wait_res == WAIT_TIMEOUT && got_code && exit_code == STILL_ACTIVE as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_older_than_its_parent_is_not_its_child() {
        // The parent of 12 had the pid 10 before; 13 belongs to 12, and 15 cannot be opened.
        let children = HashMap::from([(10, vec![11, 12]), (11, vec![14, 15]), (12, vec![13])]);
        let created = HashMap::from([(10, 100), (11, 120), (12, 50), (13, 130), (14, 120)]);
        let tree = process_tree(10, &children, |pid| created.get(&pid).map(|at| ((), *at)));
        assert_eq!(tree.into_iter().map(|(pid, ())| pid).collect::<Vec<_>>(), [10, 11, 14]);
    }
}
