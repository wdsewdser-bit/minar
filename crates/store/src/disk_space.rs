//! Free disk space, and the reserve below which new tool output is refused.

use std::path::Path;

use crate::StoreError;

/// Below this much free space new tool output is refused.
pub const DEFAULT_FAIL_CLOSED_FREE_BYTES: u64 = 1024 * 1024 * 1024;
/// Below this much free space the health view warns.
pub const DEFAULT_WARN_FREE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DiskSpaceBudget {
    pub fail_closed_free_bytes: u64,
    pub simulated_free_bytes: Option<u64>,
}

impl Default for DiskSpaceBudget {
    fn default() -> Self {
        Self { fail_closed_free_bytes: DEFAULT_FAIL_CLOSED_FREE_BYTES, simulated_free_bytes: None }
    }
}

pub(crate) fn check_disk_space_budget(
    root_dir: &Path,
    required: u64,
    budget: DiskSpaceBudget,
) -> Result<(), StoreError> {
    let available = match budget.simulated_free_bytes {
        Some(v) => v,
        None => available_disk_bytes(root_dir)?,
    };
    if available < budget.fail_closed_free_bytes
        || required > available
        || available - required < budget.fail_closed_free_bytes
    {
        return Err(StoreError::StorageFull { available_bytes: available, required_bytes: required });
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn available_disk_bytes(path: &Path) -> Result<u64, StoreError> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            lpDirectoryName: *const u16,
            lpFreeBytesAvailableToCaller: *mut u64,
            lpTotalNumberOfBytes: *mut u64,
            lpTotalNumberOfFreeBytes: *mut u64,
        ) -> i32;
    }

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut free_available: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_free: u64 = 0;
    // SAFETY: wide is null-terminated UTF-16 and output pointers are valid stack locals.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free_available, &mut total_bytes, &mut total_free) };
    if ok == 0 {
        return Err(StoreError::Io(std::io::Error::last_os_error()));
    }
    Ok(free_available)
}

#[cfg(unix)]
pub(crate) fn available_disk_bytes(path: &Path) -> Result<u64, StoreError> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| StoreError::InvalidArgument("path contains interior NUL byte".to_owned()))?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: c_path is NUL-terminated and stat is valid stack memory.
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return Err(StoreError::Io(std::io::Error::last_os_error()));
    }
    let avail = (stat.f_bavail as u128).saturating_mul(stat.f_frsize as u128);
    Ok(avail.min(u64::MAX as u128) as u64)
}

#[cfg(not(any(windows, unix)))]
pub(crate) fn available_disk_bytes(_path: &Path) -> Result<u64, StoreError> {
    Ok(u64::MAX)
}
