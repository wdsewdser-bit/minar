//! Job Objects: a group of processes that ends together.

use super::*;
use std::mem::{size_of, zeroed};
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_MORE_DATA, FALSE, HANDLE, TRUE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject, JOBOBJECT_BASIC_PROCESS_ID_LIST,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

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
        job.set_limits(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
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
        let handle =
            unsafe { OpenJobObjectW(JOB_OBJECT_QUERY | JOB_OBJECT_TERMINATE, FALSE, Self::wide_name(name).as_ptr()) };
        if handle.is_null() {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) { Ok(None) } else { Err(error) };
        }
        Ok(Some(Self { handle, retention_name: None }))
    }

    pub(crate) fn matches_member_start(&self, pid: u32, created: u64) -> io::Result<Option<bool>> {
        use windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;
        use windows_sys::Win32::System::{JobObjects::IsProcessInJob, Threading::PROCESS_QUERY_LIMITED_INFORMATION};
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) };
        if handle.is_null() {
            let error = io::Error::last_os_error();
            // The root shell may already be gone. Check the recorded descendants too.
            return if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) { Ok(None) } else { Err(error) };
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

    /// Dropping the group no longer ends it.
    pub(crate) fn leave_running(&self) -> io::Result<()> {
        self.set_limits(0)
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
