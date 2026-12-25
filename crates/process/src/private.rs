//! Files and folders that only the current user may open.

use std::{io, path::Path};

/// What the current user may do with the file or folder. Everybody else may do nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Full,
}

/// Give `path` to the current user alone. Do it before anything secret is in it.
#[cfg(unix)]
pub fn restrict_to_user(path: &Path, access: Access) -> io::Result<()> {
    use std::{fs, os::unix::fs::PermissionsExt};
    let rights = if access == Access::Full { 0o600 } else { 0o400 };
    // A folder can only be entered with the right to execute.
    let enter = if fs::metadata(path)?.is_dir() { 0o100 } else { 0 };
    fs::set_permissions(path, fs::Permissions::from_mode(rights | enter))
}

/// Give `path` to the current user alone. Do it before anything secret is in it.
#[cfg(windows)]
pub fn restrict_to_user(path: &Path, access: Access) -> io::Result<()> {
    // The rights of a folder also apply to what is created in it later.
    let inherit = if std::fs::metadata(path)?.is_dir() { "OICI" } else { "" };
    let rights = if access == Access::Full { "FA" } else { "FR" };
    // "P" drops what the folder above would grant.
    set_access_list(path, &format!("D:P(A;{inherit};{rights};;;{})", user_sid()?))
}

#[cfg(windows)]
fn set_access_list(path: &Path, descriptor: &str) -> io::Result<()> {
    use std::{os::windows::ffi::OsStrExt, ptr::null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW, SetFileSecurityW,
            DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
        },
    };
    let descriptor: Vec<u16> = descriptor.encode_utf16().chain([0]).collect();
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut security = null_mut();
    // SAFETY: both strings end with a zero, and the descriptor is freed once, after its last use.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(descriptor.as_ptr(), 1, &mut security, null_mut()) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let parts = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
        let set = SetFileSecurityW(path.as_ptr(), parts, security);
        let error = io::Error::last_os_error();
        LocalFree(security);
        if set == 0 {
            return Err(error);
        }
    }
    Ok(())
}

/// The security identifier of the user this process runs as. The owner of a file can be another one: files that an
/// elevated process creates may belong to the group of the administrators.
#[cfg(windows)]
fn user_sid() -> io::Result<String> {
    use std::ptr::null_mut;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, LocalFree},
        Security::{Authorization::ConvertSidToStringSidW, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    // SAFETY: the buffer has the size the system asked for and the alignment of a pointer, which is that of TOKEN_USER.
    // The text ends with a zero and is freed once, after it was copied.
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut size = 0;
        GetTokenInformation(token, TokenUser, null_mut(), 0, &mut size);
        let mut data = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        let known = GetTokenInformation(token, TokenUser, data.as_mut_ptr().cast(), size, &mut size);
        let error = io::Error::last_os_error();
        CloseHandle(token);
        if known == 0 {
            return Err(error);
        }
        let user = &*data.as_ptr().cast::<TOKEN_USER>();
        let mut text = null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let length = (0..).take_while(|at| *text.add(*at) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
        LocalFree(text.cast());
        Ok(sid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_file_that_may_only_be_read_cannot_be_changed() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("secret");
        fs::write(&file, "one").unwrap();
        restrict_to_user(&file, Access::Read).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "one");
        // The administrator of a Unix system may write everywhere.
        if cfg!(windows) {
            assert_eq!(fs::write(&file, "two").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        }
        restrict_to_user(&file, Access::Full).unwrap();
        fs::write(&file, "two").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "two");
    }

    #[test]
    fn a_private_folder_can_still_be_used() {
        let folder = tempfile::tempdir().unwrap();
        restrict_to_user(folder.path(), Access::Full).unwrap();
        fs::write(folder.path().join("inside"), "text").unwrap();
        assert_eq!(fs::read_to_string(folder.path().join("inside")).unwrap(), "text");
    }

    /// The access list of a file or folder as text: "P" if it takes nothing from the folder above, then a group in
    /// brackets for each entry.
    #[cfg(windows)]
    fn access_list(path: &Path) -> String {
        use std::{os::windows::ffi::OsStrExt, ptr::null_mut};
        use windows_sys::Win32::{
            Foundation::LocalFree,
            Security::{
                Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW, GetFileSecurityW,
                DACL_SECURITY_INFORMATION,
            },
        };
        let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let (mut size, mut text) = (0, null_mut());
        // SAFETY: the buffer has the size the system asked for. The text ends with a zero and is freed once, after it
        // was copied.
        unsafe {
            GetFileSecurityW(path.as_ptr(), DACL_SECURITY_INFORMATION, null_mut(), 0, &mut size);
            let mut data = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
            let data = data.as_mut_ptr().cast();
            assert_ne!(GetFileSecurityW(path.as_ptr(), DACL_SECURITY_INFORMATION, data, size, &mut size), 0);
            let parts = DACL_SECURITY_INFORMATION;
            assert_ne!(ConvertSecurityDescriptorToStringSecurityDescriptorW(data, 1, parts, &mut text, null_mut()), 0);
            let length = (0..).take_while(|at| *text.add(*at) != 0).count();
            let list = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
            LocalFree(text.cast());
            list
        }
    }

    #[cfg(windows)]
    #[test]
    fn others_have_no_rights() {
        let folder = tempfile::tempdir().unwrap();
        let (file, later) = (folder.path().join("secret"), folder.path().join("later"));
        fs::write(&file, "").unwrap();
        for (path, access, entry) in [
            (&*file, Access::Read, "D:P(A;;FR;;;"),
            (&*file, Access::Full, "D:P(A;;FA;;;"),
            (folder.path(), Access::Full, "D:P(A;OICI;FA;;;"),
        ] {
            restrict_to_user(path, access).unwrap();
            let list = access_list(path);
            assert!(list.starts_with(entry) && list.matches('(').count() == 1, "{list}");
        }
        fs::write(&later, "").unwrap();
        let list = access_list(&later);
        assert!(list.contains(";FA;;;") && list.matches('(').count() == 1, "{list}");
    }

    /// Otherwise the caller would write its secret into a file that others can read.
    #[cfg(windows)]
    #[test]
    fn rights_that_cannot_be_changed_are_an_error() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("secret");
        fs::write(&file, "").unwrap();
        // "OW": even the owner may only read.
        set_access_list(&file, "D:P(A;;FR;;;OW)").unwrap();
        assert_eq!(restrict_to_user(&file, Access::Full).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }

    #[cfg(unix)]
    #[test]
    fn others_have_no_rights() {
        use std::os::unix::fs::PermissionsExt;
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("secret");
        fs::write(&file, "").unwrap();
        for (path, access, expected) in
            [(folder.path(), Access::Full, 0o700), (&*file, Access::Full, 0o600), (&*file, Access::Read, 0o400)]
        {
            restrict_to_user(path, access).unwrap();
            assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o777, expected);
        }
    }
}
