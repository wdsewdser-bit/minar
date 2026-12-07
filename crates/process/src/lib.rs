//! Shared constructor for child processes, including those started by a windowless parent.

pub mod keeper;
use std::{ffi::OsStr, process::Command};

#[cfg(windows)]
pub use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{CREATE_NEW_CONSOLE, CREATE_NO_WINDOW, DETACHED_PROCESS};

/// Create a command without a console window on Windows; other platforms are unchanged.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    set_windows_flags(&mut cmd, 0);
    cmd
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
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
    }
}
