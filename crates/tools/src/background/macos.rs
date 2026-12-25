//! macOS: libproc, a part of the system library, describes every process.
use super::{invalid, ProcStat};
use std::{
    ffi::{c_char, c_int, c_void},
    io,
    mem::{size_of, MaybeUninit},
};

pub(crate) const REGISTRY: &str = "jobs-macos.json";

const PROC_PIDTBSDINFO: c_int = 3;
const PROC_PGRP_ONLY: u32 = 2;
const SZOMB: u32 = 5;

/// `struct proc_bsdinfo` of <sys/proc_info.h>.
#[repr(C)]
struct BsdInfo {
    flags: u32,
    status: u32,
    ids: [u32; 10],
    names: [u8; 48],
    files: u32,
    group: u32,
    job: [u32; 4],
    start_seconds: u64,
    start_microseconds: u64,
}
const _: () = assert!(size_of::<BsdInfo>() == 136);

extern "C" {
    fn proc_pidinfo(pid: c_int, flavor: c_int, arg: u64, buffer: *mut c_void, size: c_int) -> c_int;
    fn proc_listpids(kind: u32, info: u32, buffer: *mut c_void, size: c_int) -> c_int;
    fn sysctlbyname(name: *const c_char, old: *mut c_void, old_len: *mut usize, new: *mut c_void, len: usize) -> c_int;
    fn getsid(pid: c_int) -> c_int;
}

pub(crate) fn read_stat(pid: u32) -> io::Result<ProcStat> {
    let pid = c_int::try_from(pid).map_err(|_| invalid("invalid process ID"))?;
    let mut info = MaybeUninit::<BsdInfo>::uninit();
    let size = size_of::<BsdInfo>() as c_int;
    // SAFETY: the buffer has the size that is passed with it.
    if unsafe { proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), size) } != size {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call has filled all of it, and every bit pattern is a valid value.
    let info = unsafe { info.assume_init() };
    // SAFETY: only asks for the number of the session.
    let session = unsafe { getsid(pid) };
    Ok(ProcStat {
        group: info.group,
        session: u32::try_from(session).map_err(|_| io::Error::last_os_error())?,
        start: info.start_seconds * 1_000_000 + info.start_microseconds,
        live: info.status != SZOMB,
    })
}

/// Every process that may belong to the group.
pub(super) fn candidates(pgid: u32) -> io::Result<Vec<u32>> {
    let mut pids = vec![0u32; 256];
    loop {
        let size = pids.len() * size_of::<u32>();
        // SAFETY: the buffer has the size that is passed with it.
        let used = unsafe { proc_listpids(PROC_PGRP_ONLY, pgid, pids.as_mut_ptr().cast(), size as c_int) };
        let used = usize::try_from(used).map_err(|_| io::Error::last_os_error())?;
        if used < size {
            pids.truncate(used / size_of::<u32>());
            pids.retain(|&pid| pid != 0);
            return Ok(pids);
        }
        pids.resize(pids.len() * 2, 0);
    }
}

pub(super) fn boot_id() -> io::Result<String> {
    let (mut text, mut len) = ([0u8; 64], 64usize);
    // SAFETY: the buffer has the size that is passed with it, and the name ends with a zero byte.
    let result = unsafe {
        sysctlbyname(c"kern.bootsessionuuid".as_ptr(), text.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0)
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    let text = text[..len.min(64)].split(|&b| b == 0).next().unwrap_or_default();
    Ok(String::from_utf8_lossy(text).into_owned())
}
