//! Windows 进程树管控（Job Object + ToolHelp 降级强杀）、可取消管道读取、
//! 有界清理与后台兜底回收、非 UTF-8 字节流解码及超时/取消联合等待（W10）。
//! Windows process-tree isolation (Job Object + ToolHelp fallback), cancellable pipe I/O,
//! bounded cleanup with background reaper, lossy raw-byte decoding, and timeout/cancel wait (W10).

use harness_types::{Clock, SystemClock};
#[cfg(windows)]
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::jobs::CancelToken;

/// 默认单次命令输出最大捕获字节数（4 MiB），超出部分丢弃但继续排空管道防止死锁。
/// Default per-stream capture limit (4 MiB); excess bytes are drained without blocking the child.
pub const DEFAULT_MAX_CAPTURE_BYTES: usize = 4 * 1024 * 1024;

/// 默认清理阶段硬上限（1.5 秒），超时后转交后台回收线程并返回 cleanup_incomplete=true。
/// Default hard deadline for cleanup phase (1.5s); hands off to background reaper on overrun.
pub const DEFAULT_CLEANUP_TIMEOUT: Duration = Duration::from_millis(1500);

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
    // Detached cmd can keep its original OEM page even after chcp. Only try
    // OEM on a line without any valid multibyte UTF-8, never on a whole stream.
    #[cfg(windows)]
    if std::str::from_utf8(raw).is_err() {
        use windows_sys::Win32::Globalization::{MultiByteToWideChar, CP_OEMCP, MB_ERR_INVALID_CHARS};
        let mut text = String::new();
        let mut lossy = false;
        for line in raw.split_inclusive(|b| *b == b'\n') {
            if let Ok(valid) = std::str::from_utf8(line) {
                text.push_str(valid);
                continue;
            }
            if line.utf8_chunks().all(|chunk| chunk.valid().is_ascii()) {
                if let Ok(len) = i32::try_from(line.len()) {
                    let mut wide = vec![0; line.len()];
                    let n = unsafe {
                        MultiByteToWideChar(CP_OEMCP, MB_ERR_INVALID_CHARS, line.as_ptr(), len, wide.as_mut_ptr(), len)
                    };
                    if n > 0 {
                        if let Ok(valid) = String::from_utf16(&wide[..n as usize]) {
                            text.push_str(&valid);
                            continue;
                        }
                    }
                }
            }
            text.push_str(&String::from_utf8_lossy(line));
            lossy = true;
        }
        return DecodedOutput { text, lossy, raw: raw.to_vec() };
    }
    match std::str::from_utf8(raw) {
        Ok(valid) => DecodedOutput { text: valid.to_owned(), lossy: false, raw: raw.to_vec() },
        Err(_) => DecodedOutput { text: String::from_utf8_lossy(raw).into_owned(), lossy: true, raw: raw.to_vec() },
    }
}

#[test]
fn bad_byte_keeps_utf8_around_it() {
    let raw = ["中文".as_bytes(), &[0xff], "结尾".as_bytes()].concat();
    let decoded = decode_raw_output(&raw);
    assert!(decoded.lossy);
    assert_eq!(decoded.text, "中文�结尾");
}

/// A thread that wakes up late (a busy machine) must not turn a finished command into one that was cut off.
#[test]
fn a_command_that_has_ended_is_complete_even_after_the_deadline() {
    let mut command = Command::new(if cfg!(windows) { "cmd" } else { "sh" });
    command.args([if cfg!(windows) { "/c" } else { "-c" }, "exit 7"]);
    let config = ProcessTreeRunConfig { timeout: Duration::from_secs(1), ..Default::default() };
    let look_late = |pid: u32| {
        while is_process_alive(pid) {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_secs(1));
    };
    let outcome = run_command_in_job(command, config, &CancelToken::new(), Some(&look_late)).unwrap();
    assert_eq!((outcome.status, outcome.exit_code), (ProcessTreeStatus::Completed, Some(7)));
}

/// On a busy machine the reader may get its first turn after the command has ended and reading was stopped.
#[test]
fn a_reader_that_is_told_to_stop_first_returns_what_was_written() {
    let (reader, mut writer) = io::pipe().unwrap();
    writer.write_all(b"the end").unwrap();
    let stop = AtomicBool::new(true);
    let mut text = String::new();
    OutputPipe::new(reader, &stop, true).read_to_string(&mut text).unwrap();
    assert_eq!(text, "the end");
    drop(writer);
}

#[test]
fn a_process_that_never_stops_writing_does_not_hold_the_reader() {
    let (reader, mut writer) = io::pipe().unwrap();
    let endless = std::thread::spawn(move || while writer.write_all(&[b'x'; 4096]).is_ok() {});
    let stop = AtomicBool::new(true);
    let mut data = Vec::new();
    OutputPipe::new(reader, &stop, true).read_to_end(&mut data).unwrap();
    assert!(data.len() <= PIPE_CAPACITY, "{}", data.len());
    endless.join().unwrap();
}

/// 可注入的 Windows Job Object 加入接口（用于测试模拟父 Job 限制导致加入失败时的降级路径）。
/// Injectable Job Object assignment trait (enables testing fallback when nested-job assignment fails).
pub trait JobAssigner: Send + Sync {
    fn assign_process(&self, job: &JobObject, process_handle: usize, pid: u32) -> io::Result<()>;
}

/// 默认系统 Job Object 加入实现 / Default OS Job Object assigner.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemJobAssigner;

/// Lets a child run that was created suspended. Tests inject one that fails.
pub trait ThreadResumer: Send + Sync {
    fn resume_threads(&self, process_handle: usize) -> io::Result<()>;
}

/// The resumer that asks the system.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemThreadResumer;

/// 进程启动控制钩子（可注入自定义 JobAssigner、ThreadResumer 与 Clock）/ Process spawn hooks.
#[derive(Clone)]
pub struct ProcessControlHooks {
    pub job_assigner: Arc<dyn JobAssigner>,
    pub thread_resumer: Arc<dyn ThreadResumer>,
    pub clock: Arc<dyn Clock>,
}

impl Default for ProcessControlHooks {
    fn default() -> Self {
        Self {
            job_assigner: Arc::new(SystemJobAssigner),
            thread_resumer: Arc::new(SystemThreadResumer),
            clock: Arc::new(SystemClock),
        }
    }
}

impl std::fmt::Debug for ProcessControlHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessControlHooks").finish()
    }
}

/// 进程树启动结果：正常绑入 Job Object，或降级为 ToolHelp 按父 PID 递归管理并附带告警。
/// Result of spawning a child into a process-tree supervisor (Job Object or ToolHelp fallback).
pub enum SpawnTreeOutcome {
    InJob { child: Child, job: Arc<JobObject> },
    DegradedToolHelp { child: Child, warning: String },
}

/// 进程树执行结束状态 / Terminal execution status of a managed process tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessTreeStatus {
    Completed,
    TimedOut,
    Cancelled,
}

/// 进程树执行配置 / Configuration for running a command inside an isolated process tree.
#[derive(Clone, Debug)]
pub struct ProcessTreeRunConfig {
    pub timeout: Duration,
    /// 可选绝对截止时间；若提供则优先使用该绝对时间点 / Optional absolute deadline.
    pub deadline: Option<Instant>,
    /// 清理阶段（等待退出、读线程、取消 I/O）的硬时间上限 / Hard deadline for cleanup phase.
    pub cleanup_timeout: Duration,
    pub max_capture_bytes: usize,
    pub stdin_bytes: Option<Vec<u8>>,
    pub hooks: ProcessControlHooks,
    /// Present only for shell calls whose descendants may outlive the command.
    pub background: Option<crate::BackgroundOwner>,
}

impl Default for ProcessTreeRunConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            deadline: None,
            cleanup_timeout: DEFAULT_CLEANUP_TIMEOUT,
            max_capture_bytes: DEFAULT_MAX_CAPTURE_BYTES,
            stdin_bytes: None,
            hooks: ProcessControlHooks::default(),
            background: None,
        }
    }
}

/// 进程树执行结果 / Outcome of a bounded-timeout, cancellable process-tree invocation.
#[derive(Clone, Debug)]
pub struct ProcessTreeOutcome {
    pub status: ProcessTreeStatus,
    pub exit_code: Option<i32>,
    pub exit_status: Option<ExitStatus>,
    pub stdout: DecodedOutput,
    pub stderr: DecodedOutput,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub cleanup_incomplete: bool,
    pub warnings: Vec<String>,
    pub duration_ms: u64,
    pub root_pid: u32,
}

#[cfg(unix)]
use std::os::fd::AsRawFd as RawPipe;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle as RawPipe;

/// The most a pipe holds. What comes after that, once the reader has been told to stop, was written later.
const PIPE_CAPACITY: usize = 64 * 1024;
const PIPE_POLL: Duration = Duration::from_millis(5);
/// How long a reader that was told to stop may take, also when the machine is busy.
const STOP_READING_LIMIT: Duration = Duration::from_secs(1);
/// How long a finished command waits for pipes that a process it left behind may hold open.
const OPEN_PIPE_LIMIT: Duration = Duration::from_millis(150);

/// One output stream of a command, read until its end or until `cancelled`.
struct OutputPipe<'a, R> {
    pipe: R,
    cancelled: &'a AtomicBool,
    /// A process that the command left behind may keep the other end open for hours: look instead of waiting.
    poll: bool,
    left_after_cancel: usize,
}

impl<'a, R: Read + RawPipe> OutputPipe<'a, R> {
    fn new(pipe: R, cancelled: &'a AtomicBool, poll: bool) -> Self {
        Self { pipe, cancelled, poll, left_after_cancel: PIPE_CAPACITY }
    }
}

impl<R: Read + RawPipe> Read for OutputPipe<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.poll {
            return if self.cancelled.load(Ordering::Acquire) { Ok(0) } else { self.pipe.read(buf) };
        }
        loop {
            // A reader that comes late (a busy machine) still returns what the command had written before it ended.
            let cancelled = self.cancelled.load(Ordering::Acquire);
            let len = if cancelled { buf.len().min(self.left_after_cancel) } else { buf.len() };
            if len == 0 {
                return Ok(0);
            }
            match read_available(&mut self.pipe, &mut buf[..len])? {
                Some(n) => {
                    if cancelled {
                        self.left_after_cancel -= n;
                    }
                    return Ok(n);
                }
                None if cancelled => return Ok(0),
                None => std::thread::sleep(PIPE_POLL),
            }
        }
    }
}

/// Read a stream to its end; keep `max_bytes` of it and drain the rest, or the command would block.
fn read_output(
    pipe: &mut impl Read,
    max_bytes: usize,
    progress: Option<crate::jobs::JobOutputTail>,
    capture: &Mutex<crate::output_limit::Capture>,
) {
    let mut buf = [0u8; 8192];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(tail) = &progress {
                    tail.push(&buf[..n]);
                }
                capture.lock().unwrap().push(&buf[..n], max_bytes);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

#[cfg(windows)]
mod win_impl {
    use super::*;
    use std::mem::{size_of, zeroed};
    use std::os::windows::io::AsRawHandle;
    use std::ptr;

    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, RtlNtStatusToDosError, ERROR_MORE_DATA, FALSE, HANDLE, INVALID_HANDLE_VALUE,
        NTSTATUS, STILL_ACTIVE, TRUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation,
        QueryInformationJobObject, SetInformationJobObject, TerminateJobObject, JOBOBJECT_BASIC_PROCESS_ID_LIST,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, GetExitCodeProcess, OpenProcess, SetEvent, TerminateProcess, WaitForMultipleObjects,
        WaitForSingleObject, CREATE_SUSPENDED, INFINITE, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        PROCESS_TERMINATE,
    };
    use windows_sys::Win32::System::IO::CancelIoEx;

    /// Windows Job Object RAII 封装：开启 JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE，
    /// 保证超时、取消或宿主退出时整棵父/子/孙进程树全部终止。
    /// RAII wrapper for a Windows Job Object configured with JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.
    pub struct JobObject {
        handle: HANDLE,
        retention_name: Option<String>,
    }

    // SAFETY: Win32 Job Object handles are kernel handles safe to send/share across threads;
    // termination & queries are kernel-synchronized, and CloseHandle only runs in Drop when last Arc drops.
    unsafe impl Send for JobObject {}
    unsafe impl Sync for JobObject {}

    impl JobObject {
        /// 创建配置了 KILL_ON_JOB_CLOSE 的匿名 Windows Job Object。
        /// Create an anonymous Windows Job Object with JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.
        pub fn new() -> io::Result<Self> {
            Self::create(None)
        }

        /// The brain itself is still kill-on-close; only explicit retained launches escape it.
        pub fn brain_job() -> io::Result<Self> {
            use windows_sys::Win32::System::JobObjects::JOB_OBJECT_LIMIT_BREAKAWAY_OK;
            let job = Self::new()?;
            job.set_limits(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK)?;
            Ok(job)
        }

        /// 只许一个进程：成员再起别的进程，系统会拒绝 / One process only: the system refuses any other its member tries to start.
        pub fn single_process() -> io::Result<Self> {
            use windows_sys::Win32::System::JobObjects::JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
            let job = Self::new()?;
            job.set_limits(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_ACTIVE_PROCESS)?;
            Ok(job)
        }

        pub fn retention_candidate() -> io::Result<Self> {
            let mut bytes = [0u8; 20];
            getrandom::getrandom(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
            Self::create(Some(format!(
                "Local\\Minar.Background.{}",
                bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
            )))
        }

        fn create(retention_name: Option<String>) -> io::Result<Self> {
            use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
            let name = retention_name.as_ref().map(|s| Self::wide_name(s));
            let handle = unsafe { CreateJobObjectW(ptr::null(), name.as_ref().map_or(ptr::null(), |s| s.as_ptr())) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            if retention_name.is_some() && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                unsafe {
                    CloseHandle(handle);
                }
                return Err(io::Error::from(io::ErrorKind::AlreadyExists));
            }
            let job = Self { handle, retention_name };
            job.set_kill_on_close(true)?;
            Ok(job)
        }

        fn wide_name(name: &str) -> Vec<u16> {
            name.encode_utf16().chain(Some(0)).collect()
        }

        pub(crate) fn retention_name(&self) -> io::Result<&str> {
            self.retention_name.as_deref().ok_or_else(|| io::Error::other("not a retention Job"))
        }

        pub(crate) fn open_retained(name: &str) -> io::Result<Option<Self>> {
            use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
            use windows_sys::Win32::System::JobObjects::OpenJobObjectW;
            // Access masks in winnt.h; windows-sys does not expose these two constants.
            const JOB_OBJECT_QUERY: u32 = 0x0004;
            const JOB_OBJECT_TERMINATE: u32 = 0x0008;
            let handle = unsafe {
                OpenJobObjectW(JOB_OBJECT_QUERY | JOB_OBJECT_TERMINATE, FALSE, Self::wide_name(name).as_ptr())
            };
            if handle.is_null() {
                let error = io::Error::last_os_error();
                return if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) { Ok(None) } else { Err(error) };
            }
            Ok(Some(Self { handle, retention_name: None }))
        }

        pub(crate) fn matches_member_start(&self, pid: u32, created: u64) -> io::Result<Option<bool>> {
            use windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;
            use windows_sys::Win32::System::{
                JobObjects::IsProcessInJob, Threading::PROCESS_QUERY_LIMITED_INFORMATION,
            };
            let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) };
            if handle.is_null() {
                let error = io::Error::last_os_error();
                // The root shell may already be gone. Check the recorded descendants too.
                return if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                    Ok(None)
                } else {
                    Err(error)
                };
            }
            let mut member = FALSE;
            let result = if unsafe { IsProcessInJob(handle, self.handle, &mut member) } == 0 {
                Err(io::Error::last_os_error())
            } else if member == FALSE {
                Ok(None) // PID reused outside this Job: not a termination target.
            } else {
                process_creation_time(handle as usize).map(|actual| Some(actual == created))
            };
            unsafe {
                CloseHandle(handle);
            }
            result
        }

        /// A temporary Windows object loses its name when the last handle closes.
        /// Give only verified members query-only handles so a later serve can reopen it.
        /// Those in `pinned_before` already hold one.
        pub(crate) fn pin_to_members(&self, pinned_before: &[(u32, u64)]) -> io::Result<Vec<(u32, u64)>> {
            use windows_sys::Win32::Foundation::DuplicateHandle;
            use windows_sys::Win32::System::{
                JobObjects::IsProcessInJob,
                Threading::{GetCurrentProcess, PROCESS_DUP_HANDLE},
            };
            let mut buf = [0usize; 128];
            let ok = unsafe {
                QueryInformationJobObject(
                    self.handle,
                    JobObjectBasicProcessIdList,
                    buf.as_mut_ptr().cast(),
                    size_of::<[usize; 128]>() as u32,
                    ptr::null_mut(),
                )
            };
            if ok == 0 && unsafe { GetLastError() } != ERROR_MORE_DATA {
                return Err(io::Error::last_os_error());
            }
            let list = unsafe { &*buf.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() };
            let offset = std::mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList) / size_of::<usize>();
            let count = (list.NumberOfProcessIdsInList as usize).min(buf.len() - offset);
            let mut pinned = Vec::new();
            for &pid in &buf[offset..offset + count] {
                let Ok(pid) = u32::try_from(pid) else { continue };
                if pid == 0 {
                    continue;
                }
                let member = unsafe { OpenProcess(PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) };
                if member.is_null() {
                    continue;
                }
                let mut belongs = FALSE;
                if unsafe { IsProcessInJob(member, self.handle, &mut belongs) } != 0 && belongs != FALSE {
                    if let Ok(created) = process_creation_time(member as usize) {
                        let mut remote = ptr::null_mut();
                        // The Job does not permit breakaway: ordinary inheritance stays in this Job.
                        if pinned_before.contains(&(pid, created))
                            || unsafe {
                                DuplicateHandle(GetCurrentProcess(), self.handle, member, &mut remote, 0x0004, TRUE, 0)
                            } != 0
                        {
                            pinned.push((pid, created));
                        }
                    }
                }
                unsafe {
                    CloseHandle(member);
                }
            }
            Ok(pinned)
        }

        #[cfg(test)]
        pub(crate) fn kill_on_close(&self) -> io::Result<bool> {
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
            let ok = unsafe {
                QueryInformationJobObject(
                    self.handle,
                    JobObjectExtendedLimitInformation,
                    (&mut info as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(info.BasicLimitInformation.LimitFlags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE != 0)
        }

        pub(crate) fn set_kill_on_close(&self, enabled: bool) -> io::Result<()> {
            self.set_limits(if enabled { JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE } else { 0 })
        }

        fn set_limits(&self, flags: u32) -> io::Result<()> {
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
            info.BasicLimitInformation.LimitFlags = flags;
            info.BasicLimitInformation.ActiveProcessLimit = 1; // read only with JOB_OBJECT_LIMIT_ACTIVE_PROCESS
            let ok = unsafe {
                SetInformationJobObject(
                    self.handle,
                    JobObjectExtendedLimitInformation,
                    (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        }

        /// Assign a process handle into this Job Object (all descendants inherit membership).
        // The kernel checks the handle; it is never dereferenced here.
        #[allow(clippy::not_unsafe_ptr_arg_deref)]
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

        /// 轮询等待直到 Job Object 内全部进程彻底退出或到达绝对截止时间 / Wait until job is empty or deadline.
        pub fn wait_until_empty_deadline(&self, deadline: Instant) -> bool {
            loop {
                match self.active_process_count() {
                    Ok(0) => return true,
                    Ok(_) => {}
                    Err(_) => return false,
                }
                if Instant::now() >= deadline {
                    return false;
                }
                let rem = deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(rem.min(Duration::from_millis(5)));
            }
        }

        /// 轮询等待直到 Job Object 内全部进程彻底退出或超时 / Wait until all processes in the job exit.
        pub fn wait_until_empty(&self, timeout: Duration) -> bool {
            self.wait_until_empty_deadline(Instant::now() + timeout)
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

    impl JobAssigner for SystemJobAssigner {
        fn assign_process(&self, job: &JobObject, process_handle: usize, _pid: u32) -> io::Result<()> {
            job.assign_process(process_handle as HANDLE)
        }
    }

    impl ThreadResumer for SystemThreadResumer {
        fn resume_threads(&self, process_handle: usize) -> io::Result<()> {
            resume_process(process_handle as HANDLE)
        }
    }

    /// Win32 手动重置事件对象（用于即时取消等待与守护退出监视）/ Win32 manual-reset event.
    pub(crate) struct WinEvent {
        handle: HANDLE,
    }

    unsafe impl Send for WinEvent {}
    unsafe impl Sync for WinEvent {}

    impl WinEvent {
        pub(crate) fn new_manual_reset() -> io::Result<Self> {
            let handle = unsafe { CreateEventW(ptr::null(), TRUE, FALSE, ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { handle })
        }

        pub(crate) fn new_auto_reset() -> io::Result<Self> {
            let handle = unsafe { CreateEventW(ptr::null(), FALSE, FALSE, ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { handle })
        }

        pub(crate) fn signal(&self) {
            unsafe {
                SetEvent(self.handle);
            }
        }

        pub(crate) fn raw(&self) -> HANDLE {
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

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtResumeProcess(process: HANDLE) -> NTSTATUS;
    }

    /// Lets a process run that was created suspended. `ResumeThread` needs the main thread, which std keeps to itself:
    /// to find it takes a snapshot of all threads of the machine, a third of a second for each command on a busy one.
    fn resume_process(process: HANDLE) -> io::Result<()> {
        let status = unsafe { NtResumeProcess(process) };
        if status < 0 {
            return Err(io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32));
        }
        Ok(())
    }

    /// 降级路径：当嵌套 Job Object 加入失败时，使用 ToolHelp 进程快照按父进程 ID 递归收集并终止整棵进程树。
    /// Degraded fallback: recursively collect and terminate root_pid + all descendants via ToolHelp snapshot.
    pub fn terminate_process_tree_toolhelp(root_pid: u32, exit_code: u32, deadline: Instant) -> bool {
        if root_pid == 0 {
            return true;
        }
        let mut waited_handles: Vec<HANDLE> = Vec::new();
        let mut seen_pids: HashSet<u32> = HashSet::new();

        for _pass in 0..2 {
            let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
            if snap == INVALID_HANDLE_VALUE {
                break;
            }
            let mut pe: PROCESSENTRY32W = unsafe { zeroed() };
            pe.dwSize = size_of::<PROCESSENTRY32W>() as u32;

            let mut children_map: HashMap<u32, Vec<u32>> = HashMap::new();
            let mut alive_set: HashSet<u32> = HashSet::new();
            if unsafe { Process32FirstW(snap, &mut pe) } != 0 {
                loop {
                    alive_set.insert(pe.th32ProcessID);
                    children_map.entry(pe.th32ParentProcessID).or_default().push(pe.th32ProcessID);
                    pe.dwSize = size_of::<PROCESSENTRY32W>() as u32;
                    if unsafe { Process32NextW(snap, &mut pe) } == 0 {
                        break;
                    }
                }
            }
            unsafe {
                CloseHandle(snap);
            }

            let mut order: Vec<u32> = Vec::new();
            let mut queue: VecDeque<u32> = VecDeque::new();
            let mut visited: HashSet<u32> = HashSet::new();
            if alive_set.contains(&root_pid) || children_map.contains_key(&root_pid) {
                queue.push_back(root_pid);
                visited.insert(root_pid);
            }
            while let Some(pid) = queue.pop_front() {
                order.push(pid);
                if let Some(kids) = children_map.get(&pid) {
                    for &kid in kids {
                        if visited.insert(kid) {
                            queue.push_back(kid);
                        }
                    }
                }
            }

            // 先杀后代（逆 BFS 顺序）再杀根进程 / Kill descendants (leaves-first) then root.
            let mut newly_targeted = 0usize;
            for &pid in order.iter().rev() {
                if !seen_pids.insert(pid) {
                    continue;
                }
                newly_targeted += 1;
                let h = unsafe {
                    OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid)
                };
                if !h.is_null() {
                    unsafe {
                        TerminateProcess(h, exit_code);
                    }
                    waited_handles.push(h);
                }
            }
            if newly_targeted == 0 || Instant::now() >= deadline {
                break;
            }
        }

        let mut all_gone = true;
        for h in waited_handles {
            let rem_ms = deadline.saturating_duration_since(Instant::now()).as_millis().min(u32::MAX as u128) as u32;
            let res = unsafe { WaitForSingleObject(h, rem_ms) };
            if res != WAIT_OBJECT_0 {
                all_gone = false;
            }
            unsafe {
                CloseHandle(h);
            }
        }
        all_gone && !is_process_alive(root_pid)
    }

    /// 有限等待 Child 进程退出（绝不无期限阻塞 child.wait()）/ Bounded wait for Child exit.
    pub(crate) fn bounded_wait_child(child: &mut Child, deadline: Instant) -> Option<ExitStatus> {
        let h = child.as_raw_handle() as HANDLE;
        let rem_ms = deadline.saturating_duration_since(Instant::now()).as_millis().min(u32::MAX as u128) as u32;
        let wait_res = unsafe { WaitForSingleObject(h, rem_ms) };
        if wait_res == WAIT_OBJECT_0 {
            child.wait().ok()
        } else {
            None
        }
    }

    /// 构造可取消的管道读取任务（支持通过 CancelIoEx 唤醒阻塞 ReadFile）。
    /// Spawn a cancellable pipe reader supporting CancelIoEx wakeup.
    pub(crate) struct PipeReaderHandle {
        pub(crate) rx: mpsc::Receiver<()>,
        capture: Arc<Mutex<crate::output_limit::Capture>>,
        cap: usize,
        pub(crate) join: Option<JoinHandle<()>>,
        pub(crate) cancelled: Arc<AtomicBool>,
        pub(crate) handle_slot: Arc<Mutex<Option<usize>>>,
    }

    impl PipeReaderHandle {
        fn spawn_with_mode<R: Read + AsRawHandle + Send + 'static>(
            pipe: R,
            max_bytes: usize,
            progress: Option<crate::jobs::JobOutputTail>,
            poll: bool,
        ) -> Self {
            let raw = pipe.as_raw_handle() as usize;
            let cancelled = Arc::new(AtomicBool::new(false));
            let handle_slot = Arc::new(Mutex::new(Some(raw)));
            let (tx, rx) = mpsc::sync_channel(1);

            let capture = Arc::new(Mutex::new(crate::output_limit::Capture::default()));
            let sink = capture.clone();
            let c_flag = Arc::clone(&cancelled);
            let slot = Arc::clone(&handle_slot);
            let join = std::thread::spawn(move || {
                let mut pipe = OutputPipe::new(pipe, &c_flag, poll);
                read_output(&mut pipe, max_bytes, progress, &sink);
                // Before the pipe closes: CancelIoEx must never reach a handle that belongs to somebody else by then.
                if let Ok(mut slot) = slot.lock() {
                    *slot = None;
                }
                drop(pipe);
                let _ = tx.send(());
            });

            Self { rx, capture, cap: max_bytes, join: Some(join), cancelled, handle_slot }
        }

        pub(crate) fn cancel_io(&self) {
            self.cancelled.store(true, Ordering::Release);
            if let Ok(guard) = self.handle_slot.lock() {
                if let Some(raw) = *guard {
                    unsafe {
                        CancelIoEx(raw as HANDLE, ptr::null());
                    }
                }
            }
        }

        fn snapshot(&self) -> (Vec<u8>, bool) {
            std::mem::take(&mut *self.capture.lock().unwrap()).finish(self.cap)
        }

        fn has_ended_by(&self, deadline: Instant) -> bool {
            // Disconnected: the thread has panicked, which is an end as well.
            self.rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                != Err(mpsc::RecvTimeoutError::Timeout)
        }

        /// The captured output, once the stream has ended. A stream that is still open at `deadline` gets the time
        /// that `more_time` allows; after that the reader is told to stop. `Err`: the reader is stuck.
        pub(crate) fn collect_until(
            mut self,
            deadline: Instant,
            more_time: impl FnOnce() -> Option<Instant>,
        ) -> Result<(Vec<u8>, bool), Self> {
            if !self.has_ended_by(deadline) && !more_time().is_some_and(|later| self.has_ended_by(later)) {
                let limit = Instant::now() + STOP_READING_LIMIT;
                loop {
                    // More than once: a read that begins just after the call is not cancelled by it.
                    self.cancel_io();
                    if self.has_ended_by(Instant::now() + 10 * PIPE_POLL) {
                        break;
                    }
                    if Instant::now() >= limit {
                        return Err(self);
                    }
                }
            }
            if let Some(thread) = self.join.take() {
                let _ = thread.join();
            }
            Ok(self.snapshot())
        }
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

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn PeekNamedPipe(
            pipe: HANDLE,
            buffer: *mut std::ffi::c_void,
            size: u32,
            read: *mut u32,
            available: *mut u32,
            left: *mut u32,
        ) -> i32;
    }

    /// A polled read permits initially inherited pipes to be closed without killing writers.
    pub fn read_available(pipe: &mut (impl Read + AsRawHandle), buf: &mut [u8]) -> io::Result<Option<usize>> {
        let mut available = 0;
        if unsafe {
            PeekNamedPipe(
                pipe.as_raw_handle() as HANDLE,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                &mut available,
                ptr::null_mut(),
            )
        } == 0
        {
            let err = io::Error::last_os_error();
            return if err.kind() == io::ErrorKind::BrokenPipe { Ok(Some(0)) } else { Err(err) };
        }
        let len = buf.len().min(available as usize);
        if len == 0 {
            return Ok(None);
        }
        pipe.read(&mut buf[..len]).map(Some)
    }

    /// 带可注入钩子的安全派生：先挂起创建 -> 尝试绑入 Job（失败则降级 ToolHelp + 告警，不致命退出）
    /// -> 恢复运行（失败立即终止回收并返回 Err）。
    /// Spawn suspended -> try Job assignment (degrades to ToolHelp with warning on failure) -> resume threads.
    pub fn spawn_tree_with_hooks(cmd: &mut Command, hooks: &ProcessControlHooks) -> io::Result<SpawnTreeOutcome> {
        spawn_tree(cmd, hooks, Arc::new(JobObject::new()?), false)
    }

    fn spawn_tree(
        cmd: &mut Command,
        hooks: &ProcessControlHooks,
        job: Arc<JobObject>,
        breakaway: bool,
    ) -> io::Result<SpawnTreeOutcome> {
        set_spawn_flags(cmd, breakaway);
        let mut child = cmd.spawn()?;
        let pid = child.id();
        let proc_handle = child.as_raw_handle() as usize;

        let assign_res = hooks.job_assigner.assign_process(&job, proc_handle, pid);
        let degraded_warning = match assign_res {
            Ok(()) => None,
            Err(err) => Some(format!(
                "Windows Job Object assignment failed ({err}); degraded to ToolHelp recursive PID-tree termination"
            )),
        };

        if let Err(err) = hooks.thread_resumer.resume_threads(proc_handle) {
            // It never ran: end it, and collect it within the time for cleaning up.
            let deadline = Instant::now() + DEFAULT_CLEANUP_TIMEOUT;
            if degraded_warning.is_none() {
                let _ = job.terminate(1);
                let _ = job.wait_until_empty_deadline(deadline);
            } else {
                let _ = terminate_process_tree_toolhelp(pid, 1, deadline);
            }
            let _ = child.kill();
            if bounded_wait_child(&mut child, deadline).is_none() {
                spawn_reaper_thread(
                    Some(child),
                    if degraded_warning.is_none() { Some(job) } else { None },
                    None,
                    None,
                    pid,
                );
            }
            return Err(err);
        }

        match degraded_warning {
            None => Ok(SpawnTreeOutcome::InJob { child, job }),
            Some(warning) => {
                drop(job);
                Ok(SpawnTreeOutcome::DegradedToolHelp { child, warning })
            }
        }
    }

    /// 兼容原有 API：要求必须成功加入 Job Object（失败时清理挂起进程并返回错误）。
    pub fn spawn_in_job(cmd: &mut Command, job: &JobObject) -> io::Result<Child> {
        spawn_in_job_with_breakaway(cmd, job, false)
    }

    fn set_spawn_flags(cmd: &mut Command, breakaway: bool) {
        use windows_sys::Win32::System::Threading::CREATE_BREAKAWAY_FROM_JOB;
        harness_process::set_windows_flags(
            cmd,
            CREATE_SUSPENDED | if breakaway { CREATE_BREAKAWAY_FROM_JOB } else { 0 },
        );
    }

    pub(crate) fn spawn_in_job_with_breakaway(
        cmd: &mut Command,
        job: &JobObject,
        breakaway: bool,
    ) -> io::Result<Child> {
        set_spawn_flags(cmd, breakaway);
        let mut child = cmd.spawn()?;
        let proc_handle = child.as_raw_handle() as HANDLE;

        if let Err(err) = job.assign_process(proc_handle) {
            let _ = child.kill();
            let _ = bounded_wait_child(&mut child, Instant::now() + DEFAULT_CLEANUP_TIMEOUT);
            return Err(err);
        }
        if let Err(err) = resume_process(proc_handle) {
            let _ = job.terminate(1);
            let _ = child.kill();
            let _ = bounded_wait_child(&mut child, Instant::now() + DEFAULT_CLEANUP_TIMEOUT);
            return Err(err);
        }
        Ok(child)
    }

    /// 后台兜底回收线程：当清理超时仍未完成时接管残留进程句柄与读线程，防止阻塞主路径同时保留回收责任。
    /// Background reaper taking over lingering child/job/pipe handles after cleanup deadline expires.
    pub(crate) fn spawn_reaper_thread(
        mut child: Option<Child>,
        job: Option<Arc<JobObject>>,
        stdout_pipe: Option<PipeReaderHandle>,
        stderr_pipe: Option<PipeReaderHandle>,
        root_pid: u32,
    ) {
        let _ = std::thread::Builder::new().name("harness-process-reaper".to_owned()).spawn(move || {
            if let Some(j) = job.as_ref() {
                let _ = j.terminate(1);
                let _ = j.wait_until_empty(Duration::from_secs(5));
            } else if root_pid != 0 {
                let _ = terminate_process_tree_toolhelp(root_pid, 1, Instant::now() + Duration::from_secs(5));
            }
            if let Some(mut c) = child.take() {
                let _ = c.kill();
                let _ = bounded_wait_child(&mut c, Instant::now() + Duration::from_secs(5));
            }
            drop(job);
            if let Some(p) = stdout_pipe {
                p.cancel_io();
                if let Some(j) = p.join {
                    let _ = j.join();
                }
            }
            if let Some(p) = stderr_pipe {
                p.cancel_io();
                if let Some(j) = p.join {
                    let _ = j.join();
                }
            }
        });
    }

    /// 打开一个独立等待句柄供守护进程退出监视线程使用（WaitForMultipleObjects）。
    pub(crate) fn open_process_sync_handle(pid: u32) -> Option<HANDLE> {
        if pid == 0 {
            return None;
        }
        let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) };
        if h.is_null() {
            None
        } else {
            Some(h)
        }
    }

    pub(crate) fn wait_process_or_stop_event(proc_handle: HANDLE, stop_ev: &WinEvent) -> Option<i32> {
        let handles = [proc_handle, stop_ev.raw()];
        let res = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), FALSE, INFINITE) };
        if res == WAIT_OBJECT_0 {
            let mut code: u32 = 1;
            let ok = unsafe { GetExitCodeProcess(proc_handle, &mut code) } != 0;
            unsafe {
                CloseHandle(proc_handle);
            }
            Some(if ok { code as i32 } else { 1 })
        } else {
            unsafe {
                CloseHandle(proc_handle);
            }
            None
        }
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

    /// 在 Windows Job Object（或降级 ToolHelp）中运行命令，支持绝对 deadline、即时取消与有界清理。
    /// Run a command inside a Windows Job Object (with ToolHelp fallback), supporting absolute deadline,
    /// instant cancellation, and bounded cleanup with background reaper.
    pub fn run_command_in_job(
        mut cmd: Command,
        config: ProcessTreeRunConfig,
        cancel: &CancelToken,
        on_pid: Option<&dyn Fn(u32)>,
    ) -> io::Result<ProcessTreeOutcome> {
        let clock = Arc::clone(&config.hooks.clock);
        let manual_clock = clock.is_manual();
        let started = Instant::now();
        let started_mono_ms = clock.monotonic_ms();
        let deadline = config.deadline.unwrap_or_else(|| started + config.timeout);
        let _job_execution = cancel.start_job_execution(deadline);
        let deadline_mono_ms = started_mono_ms.saturating_add(if config.deadline.is_some() {
            deadline.saturating_duration_since(started).as_millis() as u64
        } else {
            config.timeout.as_millis() as u64
        });

        if cancel.is_cancelled() {
            return Ok(ProcessTreeOutcome {
                status: ProcessTreeStatus::Cancelled,
                exit_code: None,
                exit_status: None,
                stdout: decode_raw_output(&[]),
                stderr: decode_raw_output(&[]),
                stdout_truncated: false,
                stderr_truncated: false,
                cleanup_incomplete: false,
                warnings: Vec::new(),
                duration_ms: 0,
                root_pid: 0,
            });
        }
        let initial_expired =
            if manual_clock { clock.monotonic_ms() >= deadline_mono_ms } else { Instant::now() >= deadline };
        if initial_expired {
            return Ok(ProcessTreeOutcome {
                status: ProcessTreeStatus::TimedOut,
                exit_code: None,
                exit_status: None,
                stdout: decode_raw_output(&[]),
                stderr: decode_raw_output(&[]),
                stdout_truncated: false,
                stderr_truncated: false,
                cleanup_incomplete: false,
                warnings: Vec::new(),
                duration_ms: 0,
                root_pid: 0,
            });
        }

        let clock_ev = if manual_clock { Some(Arc::new(WinEvent::new_auto_reset()?)) } else { None };
        if config.stdin_bytes.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let tree = if let Some(owner) = config.background.as_ref() {
            spawn_tree(&mut cmd, &config.hooks, Arc::new(JobObject::retention_candidate()?), owner.breakaway)?
        } else {
            spawn_tree_with_hooks(&mut cmd, &config.hooks)?
        };
        let (mut child, mut job, mut warnings) = match tree {
            SpawnTreeOutcome::InJob { child, job } => (child, Some(job), Vec::new()),
            SpawnTreeOutcome::DegradedToolHelp { child, warning } => (child, None, vec![warning]),
        };

        let root_pid = child.id();
        let created = config.background.as_ref().map(|_| process_creation_time(child.as_raw_handle() as usize));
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
        let poll = config.background.is_some();
        let stdout_pipe = child
            .stdout
            .take()
            .map(|p| PipeReaderHandle::spawn_with_mode(p, max_bytes, cancel.job_output.clone(), poll));
        let stderr_pipe = child
            .stderr
            .take()
            .map(|p| PipeReaderHandle::spawn_with_mode(p, max_bytes, cancel.job_output.clone(), poll));

        let cancel_ev = Arc::new(WinEvent::new_manual_reset()?);
        let hook_id = {
            let job_hook = job.as_ref().map(Arc::clone);
            let ev_hook = Arc::clone(&cancel_ev);
            cancel.register_abort_hook(move || {
                if let Some(j) = job_hook {
                    let _ = j.terminate(1);
                } else {
                    let _ = terminate_process_tree_toolhelp(root_pid, 1, Instant::now() + Duration::from_millis(500));
                }
                ev_hook.signal();
            })
        };

        let clock_waker_id = clock_ev.as_ref().and_then(|ev| {
            let ev_waker = Arc::clone(ev);
            clock.register_waker(Arc::new(move || ev_waker.signal()))
        });
        let handles = [
            child.as_raw_handle() as HANDLE,
            cancel_ev.raw(),
            clock_ev.as_ref().map_or(ptr::null_mut(), |ev| ev.raw()),
        ];
        let handle_count = if manual_clock { 3 } else { 2 };
        let mut outcome_status = loop {
            if cancel.is_cancelled() {
                break ProcessTreeStatus::Cancelled;
            }
            // Past the deadline the wait only looks: a command that has ended is complete, however late this thread is.
            let now = Instant::now();
            let expired = if manual_clock { clock.monotonic_ms() >= deadline_mono_ms } else { now >= deadline };
            let wait_ms = if expired {
                0
            } else if manual_clock {
                INFINITE
            } else {
                deadline.duration_since(now).as_millis().clamp(1, 60_000) as u32
            };
            let res = unsafe { WaitForMultipleObjects(handle_count, handles.as_ptr(), FALSE, wait_ms) };
            if res == WAIT_OBJECT_0 {
                if cancel.is_cancelled() {
                    break ProcessTreeStatus::Cancelled;
                }
                break ProcessTreeStatus::Completed;
            } else if res == WAIT_OBJECT_0 + 1 {
                break ProcessTreeStatus::Cancelled;
            } else if res == WAIT_TIMEOUT {
                if expired {
                    break ProcessTreeStatus::TimedOut;
                }
            } else if !(manual_clock && res == WAIT_OBJECT_0 + 2) {
                if cancel.is_cancelled() {
                    break ProcessTreeStatus::Cancelled;
                }
                break ProcessTreeStatus::TimedOut;
            }
        };

        if let Some(id) = clock_waker_id {
            clock.unregister_waker(id);
        }
        if let Some(id) = hook_id {
            cancel.unregister_abort_hook(id);
        }

        // 统一有界清理阶段：绝不无限 wait/join。
        let degraded_toolhelp = job.is_none();
        let may_leave_processes = config.background.is_some() && outcome_status == ProcessTreeStatus::Completed;
        let cleanup_started = Instant::now();
        let cleanup_deadline = cleanup_started
            + if may_leave_processes { config.cleanup_timeout.min(OPEN_PIPE_LIMIT) } else { config.cleanup_timeout };
        let mut cleanup_incomplete = false;
        let mut reaper_needed = false;
        let exit_status;

        match outcome_status {
            ProcessTreeStatus::Completed => {
                exit_status = bounded_wait_child(&mut child, cleanup_deadline);
                if exit_status.is_none() {
                    cleanup_incomplete = true;
                    reaper_needed = true;
                }
                if config.background.is_some() {
                    // Bounded pipe collection is independent of process teardown.
                } else if let Some(j) = job.as_ref() {
                    let _ = j.terminate(0);
                    if !j.wait_until_empty_deadline(cleanup_deadline) {
                        cleanup_incomplete = true;
                        reaper_needed = true;
                    }
                } else if !terminate_process_tree_toolhelp(root_pid, 0, cleanup_deadline) {
                    cleanup_incomplete = true;
                    reaper_needed = true;
                }
            }
            ProcessTreeStatus::TimedOut | ProcessTreeStatus::Cancelled => {
                if let Some(j) = job.as_ref() {
                    let _ = j.terminate(1);
                    if !j.wait_until_empty_deadline(cleanup_deadline) {
                        cleanup_incomplete = true;
                        reaper_needed = true;
                    }
                } else if !terminate_process_tree_toolhelp(root_pid, 1, cleanup_deadline) {
                    cleanup_incomplete = true;
                    reaper_needed = true;
                }
                let _ = child.kill();
                if bounded_wait_child(&mut child, cleanup_deadline).is_none() {
                    cleanup_incomplete = true;
                    reaper_needed = true;
                }
                exit_status = None;
            }
        }

        // With nobody left to hold the pipes open, the rest of the output only has to be read.
        let more_time = || {
            let nobody_left = job.as_ref().is_some_and(|job| job.wait_until_empty(Duration::ZERO));
            (may_leave_processes && nobody_left).then_some(cleanup_started + config.cleanup_timeout)
        };
        let mut collect =
            |pipe: Option<PipeReaderHandle>| match pipe.map(|p| p.collect_until(cleanup_deadline, more_time)) {
                None => (Vec::new(), false, None),
                Some(Ok((raw, truncated))) => (raw, truncated, None),
                Some(Err(stuck)) => {
                    cleanup_incomplete = true;
                    reaper_needed = true;
                    (stuck.snapshot().0, true, Some(stuck))
                }
            };
        let (raw_stdout, stdout_truncated, leftover_stdout) = collect(stdout_pipe);
        let (raw_stderr, stderr_truncated, leftover_stderr) = collect(stderr_pipe);

        if outcome_status == ProcessTreeStatus::Completed && config.background.is_some() && cancel.is_cancelled() {
            outcome_status = ProcessTreeStatus::Cancelled;
            if let Some(group) = job.as_ref() {
                let _ = group.terminate(1);
                if !group.wait_until_empty_deadline(cleanup_deadline) {
                    cleanup_incomplete = true;
                    reaper_needed = true;
                }
            }
        }
        if outcome_status == ProcessTreeStatus::Completed {
            if let (Some(owner), Some(group), Some(created)) = (config.background.as_ref(), job.as_ref(), created) {
                match created.and_then(|created| owner.retain(group, root_pid, created)) {
                    Ok(()) => {
                        job.take();
                    }
                    Err(error) => warnings.push(format!("background group could not be retained: {error}")),
                }
            }
        }

        if reaper_needed {
            warnings
                .push("process-tree cleanup incomplete before deadline; handed off to background reaper".to_owned());
            spawn_reaper_thread(
                if exit_status.is_none() { Some(child) } else { None },
                job,
                leftover_stdout,
                leftover_stderr,
                if outcome_status == ProcessTreeStatus::Completed && config.background.is_some() {
                    0
                } else {
                    root_pid
                },
            );
        } else {
            drop(job);
        }

        if degraded_toolhelp {
            // ToolHelp 快照无法追踪已断链的孙进程，降级模式终止后不得报告清理完成。
            // ToolHelp snapshots cannot track detached grandchildren; never report clean completion in fallback mode.
            cleanup_incomplete = true;
            warnings.push("ToolHelp fallback cannot track detached descendants (降级模式进程树追踪不完整)".to_owned());
        }

        let exit_status = if outcome_status == ProcessTreeStatus::Completed { exit_status } else { None };
        let exit_code = exit_status.and_then(|s| s.code());

        Ok(ProcessTreeOutcome {
            status: outcome_status,
            exit_code,
            exit_status,
            stdout: decode_raw_output(&raw_stdout),
            stderr: decode_raw_output(&raw_stderr),
            stdout_truncated,
            stderr_truncated,
            cleanup_incomplete,
            warnings,
            duration_ms: if manual_clock {
                clock.monotonic_ms().saturating_sub(started_mono_ms)
            } else {
                started.elapsed().as_millis() as u64
            },
            root_pid,
        })
    }
}

#[cfg(not(windows))]
mod unix_impl {
    use super::*;

    use std::os::raw::c_int;
    #[cfg(unix)]
    use std::os::unix::process::CommandExt;

    // POSIX process-group calls; use the existing C runtime rather than a new dependency.
    #[cfg(unix)]
    extern "C" {
        fn setsid() -> c_int;
        fn killpg(pgrp: c_int, sig: c_int) -> c_int;
    }
    // SIGKILL and ESRCH have these values on the supported Unix systems.
    const SIGKILL: c_int = 9;
    const ESRCH: c_int = 3;
    const WAIT_POLL: Duration = Duration::from_millis(5);

    #[derive(Default)]
    struct GroupState {
        pgid: Option<c_int>,
        terminated: bool,
        #[cfg(target_os = "linux")]
        capture_identity: bool,
        #[cfg(target_os = "linux")]
        leader_start: Option<u64>,
        #[cfg(target_os = "linux")]
        retained: bool,
    }

    pub struct JobObject(Mutex<GroupState>);

    impl JobObject {
        pub fn new() -> io::Result<Self> {
            Ok(Self(Mutex::new(GroupState::default())))
        }

        #[cfg(target_os = "linux")]
        pub fn retention_candidate() -> io::Result<Self> {
            Ok(Self(Mutex::new(GroupState { capture_identity: true, ..GroupState::default() })))
        }

        #[cfg(target_os = "linux")]
        pub(crate) fn retain_background(&self, owner: &crate::BackgroundOwner, pid: u32) -> io::Result<()> {
            self.register_background(pid, |start| owner.retain_group(pid, start))
        }

        // Transfer ownership only once the durable receipt has been written.
        #[cfg(target_os = "linux")]
        pub(crate) fn register_background(
            &self,
            pid: u32,
            register: impl FnOnce(u64) -> io::Result<()>,
        ) -> io::Result<()> {
            let mut group = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if group.terminated || group.retained {
                return Ok(());
            }
            let start = group
                .leader_start
                .filter(|_| group.pgid == i32::try_from(pid).ok())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing background group identity"))?;
            register(start)?;
            group.retained = true;
            Ok(())
        }

        pub fn terminate(&self, _exit_code: u32) -> io::Result<()> {
            let mut group = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pgid) = group.pgid.filter(|_| !group.terminated) {
                signal_group(pgid, SIGKILL)?;
                group.terminated = true;
            }
            Ok(())
        }

        pub fn wait_until_empty(&self, timeout: Duration) -> bool {
            self.wait_until_empty_deadline(Instant::now() + timeout)
        }

        pub fn wait_until_empty_deadline(&self, deadline: Instant) -> bool {
            let pgid = self.0.lock().unwrap_or_else(|e| e.into_inner()).pgid;
            pgid.is_none_or(|pgid| wait_group_empty(pgid, deadline))
        }
    }

    impl Drop for JobObject {
        fn drop(&mut self) {
            #[cfg(target_os = "linux")]
            if self.0.get_mut().unwrap_or_else(|e| e.into_inner()).retained {
                return;
            }
            let _ = self.terminate(1);
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn kill_background_group(pgid: u32) -> io::Result<()> {
        let pgid = i32::try_from(pgid)
            .ok()
            .filter(|&id| id > 1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid background group ID"))?;
        signal_group(pgid, SIGKILL)
    }

    fn signal_group(pgid: c_int, signal: c_int) -> io::Result<()> {
        debug_assert!(pgid > 0);
        #[cfg(unix)]
        {
            // SAFETY: pgid is positive and identifies the isolated session's process group.
            if unsafe { killpg(pgid, signal) } == -1 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(ESRCH) {
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    pub fn read_available(pipe: &mut (impl Read + std::os::fd::AsRawFd), buf: &mut [u8]) -> io::Result<Option<usize>> {
        use std::os::raw::c_short;
        #[cfg(target_os = "linux")]
        type PipeCount = std::os::raw::c_ulong;
        #[cfg(not(target_os = "linux"))]
        type PipeCount = std::os::raw::c_uint;
        const POLLIN: c_short = 1;
        #[repr(C)]
        struct PollFd {
            fd: c_int,
            events: c_short,
            revents: c_short,
        }
        extern "C" {
            fn poll(fds: *mut PollFd, nfds: PipeCount, timeout: c_int) -> c_int;
        }
        let mut fd = PollFd { fd: pipe.as_raw_fd(), events: POLLIN, revents: 0 };
        // SAFETY: fd is a valid pollfd for the duration of this call. With a single reader,
        // readiness (including HUP) cannot be consumed by another read on this pipe.
        match unsafe { poll(&mut fd, 1, 0) } {
            0 => Ok(None),
            -1 => match io::Error::last_os_error() {
                err if err.kind() == io::ErrorKind::Interrupted => Ok(None),
                err => Err(err),
            },
            _ => pipe.read(buf).map(Some),
        }
    }

    struct OutputReader {
        thread: JoinHandle<()>,
        capture: Arc<Mutex<crate::output_limit::Capture>>,
    }

    impl OutputReader {
        fn spawn(
            pipe: impl Read + std::os::fd::AsRawFd + Send + 'static,
            config: &ProcessTreeRunConfig,
            cancelled: &Arc<AtomicBool>,
            progress: Option<crate::jobs::JobOutputTail>,
        ) -> Self {
            let (poll, max_bytes) = (config.background.is_some(), config.max_capture_bytes);
            let capture = Arc::new(Mutex::new(crate::output_limit::Capture::default()));
            let (sink, cancelled) = (Arc::clone(&capture), Arc::clone(cancelled));
            let thread = std::thread::spawn(move || {
                read_output(&mut OutputPipe::new(pipe, &cancelled, poll), max_bytes, progress, &sink)
            });
            Self { thread, capture }
        }
    }

    fn wait_group_empty(pgid: c_int, deadline: Instant) -> bool {
        #[cfg(unix)]
        loop {
            // SAFETY: signal zero only queries the group. Zombies on Linux may still retain its ID.
            if unsafe { killpg(pgid, 0) } == -1 && io::Error::last_os_error().raw_os_error() == Some(ESRCH) {
                return true;
            }
            #[cfg(target_os = "linux")]
            if crate::background::group_members(pgid as u32, false).is_ok_and(|members| members.is_empty()) {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            std::thread::sleep(WAIT_POLL.min(remaining));
        }
        #[cfg(not(unix))]
        true
    }

    pub(crate) fn bounded_wait_child(child: &mut Child, deadline: Instant) -> Option<ExitStatus> {
        loop {
            if let Some(status) = child.try_wait().ok()? {
                return Some(status);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            std::thread::sleep(WAIT_POLL.min(remaining));
        }
    }

    pub(crate) fn join_until<T>(thread: JoinHandle<T>, deadline: Instant) -> Option<T> {
        while !thread.is_finished() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            std::thread::sleep(WAIT_POLL.min(remaining));
        }
        thread.join().ok()
    }

    pub(crate) fn spawn_reaper_thread(
        child: Option<Child>,
        job: Option<Arc<JobObject>>,
        _stdout_pipe: Option<JoinHandle<()>>,
        _stderr_pipe: Option<JoinHandle<()>>,
        root_pid: u32,
    ) {
        let _ = std::thread::Builder::new().name("harness-process-reaper".to_owned()).spawn(move || {
            if let Some(job) = job {
                let _ = job.terminate(1);
            } else if let Ok(pgid) = c_int::try_from(root_pid) {
                if pgid > 0 {
                    let _ = signal_group(pgid, SIGKILL);
                }
            }
            if let Some(mut child) = child {
                let _ = child.kill();
                let _ = child.wait();
            }
        });
    }

    impl JobAssigner for SystemJobAssigner {
        fn assign_process(&self, _job: &JobObject, _process_handle: usize, _pid: u32) -> io::Result<()> {
            Ok(())
        }
    }

    impl ThreadResumer for SystemThreadResumer {
        fn resume_threads(&self, _process_handle: usize) -> io::Result<()> {
            Ok(())
        }
    }

    pub fn spawn_in_job(cmd: &mut Command, job: &JobObject) -> io::Result<Child> {
        let mut group = job.0.lock().unwrap_or_else(|e| e.into_inner());
        if group.pgid.is_some() {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "process group already started"));
        }
        #[cfg(unix)]
        // SAFETY: this child-side hook only invokes the async-signal-safe setsid and checks errno.
        unsafe {
            cmd.pre_exec(|| if setsid() == -1 { Err(io::Error::last_os_error()) } else { Ok(()) });
        }
        let child = cmd.spawn()?;
        group.pgid = Some(child.id() as c_int);
        #[cfg(target_os = "linux")]
        if group.capture_identity {
            // Read while Child still owns the unreaped leader PID (even if it has exited).
            group.leader_start = crate::background::read_stat(child.id()).ok().map(|stat| stat.start);
        }
        Ok(child)
    }

    pub fn spawn_tree_with_hooks(cmd: &mut Command, _hooks: &ProcessControlHooks) -> io::Result<SpawnTreeOutcome> {
        let job = Arc::new(JobObject::new()?);
        let child = spawn_in_job(cmd, &job)?;
        Ok(SpawnTreeOutcome::InJob { child, job })
    }

    pub fn terminate_process_tree_toolhelp(root_pid: u32, _exit_code: u32, deadline: Instant) -> bool {
        let Ok(pgid) = c_int::try_from(root_pid) else { return false };
        pgid > 0 && signal_group(pgid, SIGKILL).is_ok() && wait_group_empty(pgid, deadline)
    }

    pub fn is_process_alive(pid: u32) -> bool {
        #[cfg(target_os = "linux")]
        return crate::background::read_stat(pid).is_ok_and(|stat| stat.live);
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            extern "C" {
                fn kill(pid: c_int, sig: c_int) -> c_int;
            }
            let Ok(pid) = c_int::try_from(pid) else { return false };
            // SAFETY: signal zero only checks existence; never query a group here.
            pid > 0 && (unsafe { kill(pid, 0) } == 0 || io::Error::last_os_error().raw_os_error() != Some(ESRCH))
        }
        #[cfg(not(unix))]
        false
    }

    pub fn run_command_in_job(
        mut cmd: Command,
        mut config: ProcessTreeRunConfig,
        cancel: &CancelToken,
        on_pid: Option<&dyn Fn(u32)>,
    ) -> io::Result<ProcessTreeOutcome> {
        let started = Instant::now();
        let deadline = config.deadline.unwrap_or_else(|| started + config.timeout);
        let _job_execution = cancel.start_job_execution(deadline);
        if cancel.is_cancelled() {
            return Ok(ProcessTreeOutcome {
                status: ProcessTreeStatus::Cancelled,
                exit_code: None,
                exit_status: None,
                stdout: decode_raw_output(&[]),
                stderr: decode_raw_output(&[]),
                stdout_truncated: false,
                stderr_truncated: false,
                cleanup_incomplete: false,
                warnings: Vec::new(),
                duration_ms: 0,
                root_pid: 0,
            });
        }
        if Instant::now() >= deadline {
            return Ok(ProcessTreeOutcome {
                status: ProcessTreeStatus::TimedOut,
                exit_code: None,
                exit_status: None,
                stdout: decode_raw_output(&[]),
                stderr: decode_raw_output(&[]),
                stdout_truncated: false,
                stderr_truncated: false,
                cleanup_incomplete: false,
                warnings: Vec::new(),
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

        #[cfg(target_os = "linux")]
        let job = if config.background.is_some() { JobObject::retention_candidate()? } else { JobObject::new()? };
        #[cfg(not(target_os = "linux"))]
        let job = JobObject::new()?;
        let job = Arc::new(job);
        let mut child = spawn_in_job(&mut cmd, &job)?;
        let root_pid = child.id();
        if let Some(cb) = on_pid {
            cb(root_pid);
        }

        if let Some(bytes) = config.stdin_bytes.take() {
            if let Some(mut stdin) = child.stdin.take() {
                std::thread::spawn(move || {
                    let _ = stdin.write_all(&bytes);
                });
            }
        }
        let max_bytes = config.max_capture_bytes;
        let cancelled = Arc::new(AtomicBool::new(false));
        let progress = || cancel.job_output.clone();
        let stdout = child.stdout.take().map(|pipe| OutputReader::spawn(pipe, &config, &cancelled, progress()));
        let stderr = child.stderr.take().map(|pipe| OutputReader::spawn(pipe, &config, &cancelled, progress()));

        let (mut status, mut exit_status) = loop {
            if cancel.is_cancelled() {
                break (ProcessTreeStatus::Cancelled, None);
            }
            // The time is read first: a command that has ended is complete, however late this thread is.
            let expired = Instant::now() >= deadline;
            match child.try_wait() {
                Ok(Some(st)) => break (ProcessTreeStatus::Completed, Some(st)),
                Ok(None) if !expired => {
                    std::thread::sleep(WAIT_POLL.min(deadline.saturating_duration_since(Instant::now())))
                }
                Ok(None) | Err(_) => break (ProcessTreeStatus::TimedOut, None),
            }
        };
        let keeping =
            cfg!(target_os = "linux") && config.background.is_some() && status == ProcessTreeStatus::Completed;
        let cleanup_started = Instant::now();
        let mut cleanup_deadline = cleanup_started
            + if keeping { config.cleanup_timeout.min(OPEN_PIPE_LIMIT) } else { config.cleanup_timeout };
        let mut cleanup_incomplete = !keeping && job.terminate(1).is_err();
        if exit_status.is_none() {
            let _ = child.kill();
            if bounded_wait_child(&mut child, cleanup_deadline).is_none() {
                cleanup_incomplete = true;
                spawn_reaper_thread(Some(child), Some(Arc::clone(&job)), None, None, root_pid);
            }
        }

        if keeping {
            let pending = || [&stdout, &stderr].into_iter().flatten().any(|reader| !reader.thread.is_finished());
            while pending() && !cancel.is_cancelled() {
                let remaining = cleanup_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    // With nobody left to hold the pipes open, the rest of the output only has to be read.
                    let later = cleanup_started + config.cleanup_timeout;
                    if cleanup_deadline == later || !job.wait_until_empty(Duration::ZERO) {
                        break;
                    }
                    cleanup_deadline = later;
                }
                std::thread::sleep(WAIT_POLL.min(remaining));
            }
            if pending() {
                // Stop reading without killing the processes that still have the write ends open.
                cancelled.store(true, Ordering::Release);
                cleanup_deadline = Instant::now() + STOP_READING_LIMIT;
            }
        }

        let mut collect = |reader: Option<OutputReader>| {
            let Some(OutputReader { thread, capture }) = reader else { return (Vec::new(), false) };
            let stuck = join_until(thread, cleanup_deadline).is_none();
            if stuck {
                cleanup_incomplete = true;
                cancelled.store(true, Ordering::Release);
            }
            let (data, truncated) = std::mem::take(&mut *capture.lock().unwrap()).finish(max_bytes);
            (data, truncated || stuck)
        };
        let (raw_stdout, stdout_truncated) = collect(stdout);
        let (raw_stderr, stderr_truncated) = collect(stderr);
        let mut warnings = Vec::new();
        if keeping {
            #[cfg(target_os = "linux")]
            if !cancel.is_cancelled() {
                if let Some(owner) = &config.background {
                    if let Err(error) = job.retain_background(owner, root_pid) {
                        let _ = job.terminate(1);
                        warnings.push(format!("background group could not be retained: {error}"));
                    }
                }
            }
            if cancel.is_cancelled() {
                status = ProcessTreeStatus::Cancelled;
                exit_status = None;
                cleanup_incomplete |= job.terminate(1).is_err();
            }
        }
        if cleanup_incomplete {
            warnings.push("process-tree cleanup incomplete before deadline".to_owned());
        }
        let exit_code = exit_status.and_then(|s| s.code());

        Ok(ProcessTreeOutcome {
            status,
            exit_code,
            exit_status,
            stdout: decode_raw_output(&raw_stdout),
            stderr: decode_raw_output(&raw_stderr),
            stdout_truncated,
            stderr_truncated,
            cleanup_incomplete,
            warnings,
            duration_ms: started.elapsed().as_millis() as u64,
            root_pid,
        })
    }
}

#[cfg(windows)]
pub use win_impl::read_available;
#[cfg(windows)]
pub use win_impl::{
    is_process_alive, run_command_in_job, spawn_in_job, spawn_tree_with_hooks, terminate_process_tree_toolhelp,
    JobObject,
};
#[cfg(windows)]
pub(crate) use win_impl::{process_creation_time, spawn_in_job_with_breakaway};

#[cfg(windows)]
pub(crate) use win_impl::{
    bounded_wait_child, open_process_sync_handle, spawn_reaper_thread, wait_process_or_stop_event, WinEvent,
};

#[cfg(target_os = "linux")]
pub(crate) use unix_impl::kill_background_group;
#[cfg(not(windows))]
pub use unix_impl::read_available;
#[cfg(not(windows))]
pub(crate) use unix_impl::{bounded_wait_child, join_until, spawn_reaper_thread};

#[cfg(not(windows))]
pub use unix_impl::{
    is_process_alive, run_command_in_job, spawn_in_job, spawn_tree_with_hooks, terminate_process_tree_toolhelp,
    JobObject,
};
