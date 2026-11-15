//! Windows 进程树管控（Job Object + JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE）、非 UTF-8 字节流解码与超时/取消联合等待（W10）。
//! Windows process-tree isolation (Job Object + KILL_ON_JOB_CLOSE), lossy raw-byte output decoding, and timeout/cancel wait (W10).

use std::io::{self, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::jobs::CancelToken;

/// 默认单次命令输出最大捕获字节数（4 MiB），超出部分丢弃但继续排空管道防止死锁。
/// Default per-stream capture limit (4 MiB); excess bytes are drained without blocking the child.
pub const DEFAULT_MAX_CAPTURE_BYTES: usize = 4 * 1024 * 1024;

/// 进程输出解码结果：同时保留原始字节与无损/有损 UTF-8 文本视图。
/// Decoded process stream output retaining raw bytes alongside UTF-8 lossy text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedOutput {
    pub text: String,
    pub lossy: bool,
    pub raw: Vec<u8>,
}

/// 将任意原始字节安全解码为 UTF-8（遇到非 UTF-8 字节使用 U+FFFD 替换并标记 lossy=true，绝不报错崩溃）。
/// Decode arbitrary raw bytes into UTF-8 safely (replaces invalid sequences with U+FFFD and flags lossy=true).
pub fn decode_raw_output(raw: &[u8]) -> DecodedOutput {
    match std::str::from_utf8(raw) {
        Ok(valid) => DecodedOutput {
            text: valid.to_owned(),
            lossy: false,
            raw: raw.to_vec(),
        },
        Err(_) => DecodedOutput {
            text: String::from_utf8_lossy(raw).into_owned(),
            lossy: true,
            raw: raw.to_vec(),
        },
    }
}

/// 进程树执行结束状态 / Terminal execution status of a managed process tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessTreeStatus {
    Completed,
    TimedOut,
    Cancelled,
}

/// 进程树执行配置 / Configuration for running a command inside an isolated Job Object.
#[derive(Clone, Debug)]
pub struct ProcessTreeRunConfig {
    pub timeout: Duration,
    pub max_capture_bytes: usize,
    pub stdin_bytes: Option<Vec<u8>>,
}

impl Default for ProcessTreeRunConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            max_capture_bytes: DEFAULT_MAX_CAPTURE_BYTES,
            stdin_bytes: None,
        }
    }
}

/// 进程树执行结果 / Outcome of a bounded-timeout, cancellable process-tree invocation.
#[derive(Clone, Debug)]
pub struct ProcessTreeOutcome {
    pub status: ProcessTreeStatus,
    pub exit_code: Option<i32>,
    pub exit_status: Option<std::process::ExitStatus>,
    pub stdout: DecodedOutput,
    pub stderr: DecodedOutput,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub duration_ms: u64,
    pub root_pid: u32,
}

pub(crate) fn read_pipe_bounded<R: Read>(mut pipe: R, max_bytes: usize) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 8192];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() < max_bytes {
                    let remaining = max_bytes - out.len();
                    let take = n.min(remaining);
                    out.extend_from_slice(&buf[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    (out, truncated)
}

#[cfg(windows)]
mod win_impl {
    use super::*;
    use std::mem::{size_of, zeroed};
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::ptr;

    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_MORE_DATA, FALSE, HANDLE, INVALID_HANDLE_VALUE,
        STILL_ACTIVE, TRUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicProcessIdList,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
        TerminateJobObject, JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, GetExitCodeProcess, OpenProcess, OpenThread, ResumeThread, SetEvent,
        WaitForMultipleObjects, WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, THREAD_SUSPEND_RESUME,
    };

    /// Windows Job Object RAII 封装：开启 JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE，
    /// 保证超时、取消或宿主退出时整棵父/子/孙进程树全部终止。
    /// RAII wrapper for a Windows Job Object configured with JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.
    pub struct JobObject {
        handle: HANDLE,
    }

    // SAFETY: Win32 Job Object handles are kernel handles safe to send/share across threads;
    // termination & queries are kernel-synchronized, and CloseHandle only runs in Drop when last Arc drops.
    unsafe impl Send for JobObject {}
    unsafe impl Sync for JobObject {}

    impl JobObject {
        /// 创建配置了 KILL_ON_JOB_CLOSE 的匿名 Windows Job Object。
        /// Create an anonymous Windows Job Object with JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.
        pub fn new() -> io::Result<Self> {
            // SAFETY: null security attributes and null name create a private anonymous job object.
            let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }

            // SAFETY: zero-initialized JOBOBJECT_EXTENDED_LIMIT_INFORMATION is valid per Win32 docs.
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

            let ok = unsafe {
                SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                let err = io::Error::last_os_error();
                unsafe {
                    CloseHandle(handle);
                }
                return Err(err);
            }

            Ok(Self { handle })
        }

        /// 将指定进程句柄绑入本 Job Object（后续其所有子/孙进程自动继承加入）。
        /// Assign a process handle into this Job Object (all descendants inherit membership).
        pub fn assign_process(&self, process_handle: HANDLE) -> io::Result<()> {
            let ok = unsafe { AssignProcessToJobObject(self.handle, process_handle) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// 强杀 Job Object 内全部进程（父、子、孙整棵树）/ Terminate every process in the job tree.
        pub fn terminate(&self, exit_code: u32) -> io::Result<()> {
            let ok = unsafe { TerminateJobObject(self.handle, exit_code) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// 查询 Job Object 内当前仍活跃的进程数 / Query the number of active processes in this job.
        pub fn active_process_count(&self) -> io::Result<u32> {
            let mut buf = [0usize; 128];
            let ok = unsafe {
                QueryInformationJobObject(
                    self.handle,
                    JobObjectBasicProcessIdList,
                    buf.as_mut_ptr().cast(),
                    (buf.len() * size_of::<usize>()) as u32,
                    ptr::null_mut(),
                )
            };
            // SAFETY: buf is properly aligned to usize and larger than JOBOBJECT_BASIC_PROCESS_ID_LIST.
            let list = unsafe { &*(buf.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>()) };
            if ok != 0 {
                Ok(list.NumberOfAssignedProcesses)
            } else {
                let err_code = unsafe { GetLastError() };
                if err_code == ERROR_MORE_DATA {
                    Ok(list.NumberOfAssignedProcesses.max(1))
                } else {
                    Err(io::Error::from_raw_os_error(err_code as i32))
                }
            }
        }

        /// 轮询等待直到 Job Object 内全部进程彻底退出或超时 / Wait until all processes in the job exit.
        pub fn wait_until_empty(&self, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            loop {
                match self.active_process_count() {
                    Ok(0) => return true,
                    Ok(_) => {}
                    Err(_) => return false,
                }
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Drop for JobObject {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    CloseHandle(self.handle);
                }
                self.handle = ptr::null_mut();
            }
        }
    }

    struct WinEvent {
        handle: HANDLE,
    }

    unsafe impl Send for WinEvent {}
    unsafe impl Sync for WinEvent {}

    impl WinEvent {
        fn new_manual_reset() -> io::Result<Self> {
            let handle = unsafe { CreateEventW(ptr::null(), TRUE, FALSE, ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { handle })
        }

        fn signal(&self) {
            unsafe {
                SetEvent(self.handle);
            }
        }

        fn raw(&self) -> HANDLE {
            self.handle
        }
    }

    impl Drop for WinEvent {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    CloseHandle(self.handle);
                }
                self.handle = ptr::null_mut();
            }
        }
    }

    fn resume_process_threads(pid: u32) -> io::Result<()> {
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snap == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }

        let mut entry: THREADENTRY32 = unsafe { zeroed() };
        entry.dwSize = size_of::<THREADENTRY32>() as u32;

        let mut resumed = 0usize;
        if unsafe { Thread32First(snap, &mut entry) } != 0 {
            loop {
                if entry.th32OwnerProcessID == pid {
                    let th = unsafe { OpenThread(THREAD_SUSPEND_RESUME, FALSE, entry.th32ThreadID) };
                    if !th.is_null() {
                        unsafe {
                            ResumeThread(th);
                            CloseHandle(th);
                        }
                        resumed += 1;
                    }
                }
                entry.dwSize = size_of::<THREADENTRY32>() as u32;
                if unsafe { Thread32Next(snap, &mut entry) } == 0 {
                    break;
                }
            }
        }

        unsafe {
            CloseHandle(snap);
        }

        if resumed == 0 {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("no threads found for suspended process {pid}"),
            ));
        }
        Ok(())
    }

    /// 以挂起状态启动子进程 -> 绑定至 Job Object -> 恢复主线程，彻底消除绑入前提前派生孙进程的竞态窗口。
    /// Spawn suspended -> assign to Job Object -> resume threads, eliminating pre-assignment grandchild races.
    pub fn spawn_in_job(cmd: &mut Command, job: &JobObject) -> io::Result<Child> {
        cmd.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
        let mut child = cmd.spawn()?;
        let pid = child.id();
        let proc_handle = child.as_raw_handle() as HANDLE;

        if let Err(err) = job.assign_process(proc_handle) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
        if let Err(err) = resume_process_threads(pid) {
            let _ = job.terminate(1);
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
        Ok(child)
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

    /// 在 Windows Job Object 中运行命令，支持精确超时与实时取消抢占，并在退出前清理整棵进程树。
    /// Run a command inside a Windows Job Object with bounded timeout, instant cancellation, and full tree cleanup.
    pub fn run_command_in_job(
        mut cmd: Command,
        config: ProcessTreeRunConfig,
        cancel: &CancelToken,
        on_pid: Option<&dyn Fn(u32)>,
    ) -> io::Result<ProcessTreeOutcome> {
        let started = Instant::now();
        if cancel.is_cancelled() {
            return Ok(ProcessTreeOutcome {
                status: ProcessTreeStatus::Cancelled,
                exit_code: None,
                exit_status: None,
                stdout: decode_raw_output(&[]),
                stderr: decode_raw_output(&[]),
                stdout_truncated: false,
                stderr_truncated: false,
                duration_ms: 0,
                root_pid: 0,
            });
        }

        let job = Arc::new(JobObject::new()?);
        if config.stdin_bytes.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let mut child = spawn_in_job(&mut cmd, &job)?;
        let root_pid = child.id();
        if let Some(cb) = on_pid {
            cb(root_pid);
        }

        if let Some(bytes) = config.stdin_bytes {
            if let Some(mut stdin) = child.stdin.take() {
                std::thread::spawn(move || {
                    let _ = stdin.write_all(&bytes);
                });
            }
        }

        let max_bytes = config.max_capture_bytes;
        let stdout_handle = child
            .stdout
            .take()
            .map(|pipe| std::thread::spawn(move || read_pipe_bounded(pipe, max_bytes)));
        let stderr_handle = child
            .stderr
            .take()
            .map(|pipe| std::thread::spawn(move || read_pipe_bounded(pipe, max_bytes)));

        let cancel_ev = Arc::new(WinEvent::new_manual_reset()?);
        let hook_id = {
            let job_hook = Arc::clone(&job);
            let ev_hook = Arc::clone(&cancel_ev);
            cancel.register_abort_hook(move || {
                let _ = job_hook.terminate(1);
                ev_hook.signal();
            })
        };

        let deadline = Instant::now() + config.timeout;
        let handles = [child.as_raw_handle() as HANDLE, cancel_ev.raw()];

        let outcome_status = loop {
            if cancel.is_cancelled() {
                break ProcessTreeStatus::Cancelled;
            }
            let now = Instant::now();
            if now >= deadline {
                break ProcessTreeStatus::TimedOut;
            }
            let remaining_ms = deadline
                .duration_since(now)
                .as_millis()
                .min(60_000) as u32;
            let wait_ms = remaining_ms.max(1);
            let res = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), FALSE, wait_ms) };
            if res == WAIT_OBJECT_0 {
                if cancel.is_cancelled() {
                    break ProcessTreeStatus::Cancelled;
                }
                break ProcessTreeStatus::Completed;
            } else if res == WAIT_OBJECT_0 + 1 {
                break ProcessTreeStatus::Cancelled;
            } else if res == WAIT_TIMEOUT {
                if Instant::now() >= deadline {
                    break ProcessTreeStatus::TimedOut;
                }
            } else {
                // WAIT_FAILED: fallback to timeout/cancel check
                if cancel.is_cancelled() {
                    break ProcessTreeStatus::Cancelled;
                }
                break ProcessTreeStatus::TimedOut;
            }
        };

        if let Some(id) = hook_id {
            cancel.unregister_abort_hook(id);
        }

        let exit_status = match outcome_status {
            ProcessTreeStatus::Completed => {
                let st = child.wait().ok();
                // 对一次性命令，主进程退出后同时清理残留孤儿后代（关闭 Job 也会触发 KILL_ON_JOB_CLOSE），确保管道立即 EOF。
                // Terminate any lingering orphan descendants after root exits so pipes hit EOF cleanly.
                let _ = job.terminate(0);
                let _ = job.wait_until_empty(Duration::from_millis(500));
                st
            }
            ProcessTreeStatus::TimedOut | ProcessTreeStatus::Cancelled => {
                let _ = job.terminate(1);
                let _ = job.wait_until_empty(Duration::from_secs(2));
                let _ = child.kill();
                let _ = child.wait();
                None
            }
        };
        let exit_code = exit_status.and_then(|s| s.code());

        drop(job);

        let (raw_stdout, stdout_truncated) = stdout_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let (raw_stderr, stderr_truncated) = stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        Ok(ProcessTreeOutcome {
            status: outcome_status,
            exit_code,
            exit_status,
            stdout: decode_raw_output(&raw_stdout),
            stderr: decode_raw_output(&raw_stderr),
            stdout_truncated,
            stderr_truncated,
            duration_ms: started.elapsed().as_millis() as u64,
            root_pid,
        })
    }
}

#[cfg(not(windows))]
mod unix_impl {
    use super::*;

    pub struct JobObject;

    impl JobObject {
        pub fn new() -> io::Result<Self> {
            Ok(Self)
        }

        pub fn terminate(&self, _exit_code: u32) -> io::Result<()> {
            Ok(())
        }

        pub fn wait_until_empty(&self, _timeout: Duration) -> bool {
            true
        }
    }

    pub fn spawn_in_job(cmd: &mut Command, _job: &JobObject) -> io::Result<Child> {
        cmd.spawn()
    }

    pub fn is_process_alive(pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }

    pub fn run_command_in_job(
        mut cmd: Command,
        config: ProcessTreeRunConfig,
        cancel: &CancelToken,
        on_pid: Option<&dyn Fn(u32)>,
    ) -> io::Result<ProcessTreeOutcome> {
        let started = Instant::now();
        if cancel.is_cancelled() {
            return Ok(ProcessTreeOutcome {
                status: ProcessTreeStatus::Cancelled,
                exit_code: None,
                exit_status: None,
                stdout: decode_raw_output(&[]),
                stderr: decode_raw_output(&[]),
                stdout_truncated: false,
                stderr_truncated: false,
                duration_ms: 0,
                root_pid: 0,
            });
        }
        if config.stdin_bytes.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let mut child = cmd.spawn()?;
        let root_pid = child.id();
        if let Some(cb) = on_pid {
            cb(root_pid);
        }

        if let Some(bytes) = config.stdin_bytes {
            if let Some(mut stdin) = child.stdin.take() {
                std::thread::spawn(move || {
                    let _ = stdin.write_all(&bytes);
                });
            }
        }
        let max_bytes = config.max_capture_bytes;
        let stdout_handle = child
            .stdout
            .take()
            .map(|pipe| std::thread::spawn(move || read_pipe_bounded(pipe, max_bytes)));
        let stderr_handle = child
            .stderr
            .take()
            .map(|pipe| std::thread::spawn(move || read_pipe_bounded(pipe, max_bytes)));

        let deadline = Instant::now() + config.timeout;
        let (status, exit_status) = loop {
            if cancel.is_cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                break (ProcessTreeStatus::Cancelled, None);
            }
            match child.try_wait() {
                Ok(Some(st)) => break (ProcessTreeStatus::Completed, Some(st)),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break (ProcessTreeStatus::TimedOut, None);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break (ProcessTreeStatus::TimedOut, None);
                }
            }
        };
        let exit_code = exit_status.and_then(|s| s.code());

        let (raw_stdout, stdout_truncated) = stdout_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let (raw_stderr, stderr_truncated) = stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        Ok(ProcessTreeOutcome {
            status,
            exit_code,
            exit_status,
            stdout: decode_raw_output(&raw_stdout),
            stderr: decode_raw_output(&raw_stderr),
            stdout_truncated,
            stderr_truncated,
            duration_ms: started.elapsed().as_millis() as u64,
            root_pid,
        })
    }
}

#[cfg(windows)]
pub use win_impl::{is_process_alive, run_command_in_job, spawn_in_job, JobObject};

#[cfg(not(windows))]
pub use unix_impl::{is_process_alive, run_command_in_job, spawn_in_job, JobObject};
