//! Shared constructor for child processes, including those started by a windowless parent.

pub mod keeper;
use std::{borrow::Cow, ffi::OsStr, path::Path, process::Command};

#[cfg(windows)]
pub use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_CONSOLE, CREATE_NO_WINDOW, DETACHED_PROCESS,
};

/// Windows canonicalization returns verbatim paths. Node's ESM entry-point
/// lookup and its JS realpath implementation do not accept those paths.
pub fn path_for_node(path: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    {
        use std::{
            ffi::OsString,
            os::windows::ffi::{OsStrExt, OsStringExt},
            path::{Component, PathBuf, Prefix},
        };
        if let Some(Component::Prefix(prefix)) = path.components().next() {
            let (skip, unc) = match prefix.kind() {
                Prefix::VerbatimDisk(_) => (4, false),  // \\?\C:\...
                Prefix::VerbatimUNC(_, _) => (8, true), // \\?\UNC\server\share\...
                _ => return Cow::Borrowed(path),
            };
            let mut wide = Vec::new();
            if unc {
                wide.extend([b'\\' as u16, b'\\' as u16]);
            }
            wide.extend(path.as_os_str().encode_wide().skip(skip));
            return Cow::Owned(PathBuf::from(OsString::from_wide(&wide)));
        }
    }
    Cow::Borrowed(path)
}

/// Create a command without a console window on Windows; other platforms are unchanged.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    set_windows_flags(&mut cmd, 0);
    cmd
}

/// Kill `pid` and its descendants: `taskkill /T` on Windows, the process group elsewhere
/// (children must have been started as group leaders).
pub fn kill_process_tree(pid: u32) {
    use std::process::Stdio;
    #[cfg(windows)]
    let mut cmd = {
        let mut cmd = command("taskkill");
        cmd.args(["/T", "/F", "/PID", &pid.to_string()]);
        cmd
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut cmd = command("kill");
        cmd.args(["-9", "--", &format!("-{pid}")]);
        cmd
    };
    let _ = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

/// Set additional Windows flags without overwriting the no-window policy.
/// Callers managing a Job Object may need CREATE_SUSPENDED, for example.
#[cfg(windows)]
pub fn set_windows_flags(cmd: &mut Command, additional: u32) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(windows_flags(additional));
}

#[cfg(windows)]
fn windows_flags(additional: u32) -> u32 {
    // Windows ignores CREATE_NO_WINDOW with either of these flags.
    assert_eq!(additional & (CREATE_NEW_CONSOLE | DETACHED_PROCESS), 0);
    CREATE_NO_WINDOW | additional
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use windows_sys::Win32::System::{Console::GetConsoleWindow, Threading::CREATE_SUSPENDED};

    const CHILD: &str = "HARNESS_TEST_WINDOWLESS_CHILD";

    #[test]
    fn node_paths_normalize_only_verbatim_disk_and_unc() {
        for (from, to) in [
            (r"\\?\C:\目录\child.mjs", r"C:\目录\child.mjs"),
            (
                r"\\?\UNC\server\share\child.mjs",
                r"\\server\share\child.mjs",
            ),
            (r"\\.\pipe\minar", r"\\.\pipe\minar"),
            (r"\\?\Volume{abc}\file", r"\\?\Volume{abc}\file"),
            (r"relative\child.mjs", r"relative\child.mjs"),
        ] {
            assert_eq!(path_for_node(Path::new(from)).as_ref(), Path::new(to));
        }
    }

    #[test]
    fn creation_flags_remain_windowless() {
        assert_eq!(windows_flags(0), CREATE_NO_WINDOW);
        for extra in [CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED] {
            assert_eq!(windows_flags(extra), CREATE_NO_WINDOW | extra);
        }
        for incompatible in [CREATE_NEW_CONSOLE, DETACHED_PROCESS] {
            assert!(std::panic::catch_unwind(|| windows_flags(incompatible)).is_err());
        }
    }

    #[test]
    fn child_has_no_console_window() {
        if std::env::var_os(CHILD).is_some() {
            assert!(unsafe { GetConsoleWindow() }.is_null());
            return;
        }
        let output = command(std::env::current_exe().unwrap())
            .args(["--exact", "tests::child_has_no_console_window"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}
