//! The file with the master key. Only its owner may read it.

use super::{random_secret, valid_secret};
use crate::{Error, Result};
use std::path::Path;

/// 仅在调用者指定的目录操作，测试不访问真实家目录 / Only touch the supplied directory, never the real home in tests.
pub fn load_or_create_key(directory: &Path) -> Result<String> {
    use std::{fs, io::Write};
    fs::create_dir_all(directory).map_err(|_| Error::internal())?;
    secure_path(directory, true)?;
    let path = directory.join("auth.key");
    if path.exists() {
        secure_path(&path, false)?;
        let key = fs::read_to_string(&path).map_err(|_| Error::internal())?;
        if !valid_secret(&key) {
            return Err(Error::invalid());
        }
        return Ok(key);
    }
    let key = random_secret()?;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&path).map_err(|_| Error::internal())?;
    file.write_all(key.as_bytes()).map_err(|_| Error::internal())?;
    file.sync_all().map_err(|_| Error::internal())?;
    drop(file);
    secure_path(&path, false)?;
    Ok(key)
}
#[cfg(unix)]
fn secure_path(path: &Path, directory: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(if directory { 0o700 } else { 0o400 }))
        .map_err(|_| Error::internal())
}
#[cfg(windows)]
fn secure_path(path: &Path, directory: bool) -> Result<()> {
    use std::{os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, LocalFree},
        Security::{
            Authorization::{ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW},
            GetTokenInformation, SetFileSecurityW, TokenUser, DACL_SECURITY_INFORMATION,
            PROTECTED_DACL_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    // 所有权限定的受保护 DACL，移除继承 / Protected owner-only DACL, no inherited grants.
    unsafe {
        let mut token = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(Error::internal());
        }
        let mut needed = 0;
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed);
        let mut data = vec![0usize; (needed as usize).div_ceil(size_of::<usize>())];
        let ok = GetTokenInformation(token, TokenUser, data.as_mut_ptr().cast(), needed, &mut needed);
        CloseHandle(token);
        if ok == 0 {
            return Err(Error::internal());
        }
        let user = &*(data.as_ptr().cast::<TOKEN_USER>());
        let mut sid = ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut sid) == 0 {
            return Err(Error::internal());
        }
        let mut len = 0;
        while *sid.add(len) != 0 {
            len += 1;
        }
        let sid_text = String::from_utf16_lossy(std::slice::from_raw_parts(sid, len));
        LocalFree(sid.cast());
        let rights = if directory { "OICI;FA" } else { ";FR" };
        let sddl: Vec<u16> = format!("D:P(A;{rights};;;{sid_text})").encode_utf16().chain(Some(0)).collect();
        let mut sd = ptr::null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut sd, ptr::null_mut()) == 0 {
            return Err(Error::internal());
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let ok = SetFileSecurityW(wide.as_ptr(), DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION, sd);
        LocalFree(sd);
        if ok == 0 {
            return Err(Error::internal());
        }
        Ok(())
    }
}
