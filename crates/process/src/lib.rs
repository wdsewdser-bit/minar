//! Shared constructor for child processes, including those started by a windowless parent.

pub mod browser;
mod held_files;
mod home;
mod identity;
pub mod keeper;
mod node;
mod private;
mod resource;
pub use held_files::{is_held, retry_while_held};
pub use home::{harness_home, harness_home_in, user_home, user_home_in};
pub use identity::process_start;
pub use node::node_bin;
pub use private::{restrict_to_user, Access};
pub use resource::resource;
use std::{borrow::Cow, ffi::OsStr, path::Path, process::Command};

#[cfg(windows)]
pub use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{CREATE_NEW_CONSOLE, CREATE_NO_WINDOW, DETACHED_PROCESS};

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

/// The exit code of a process. If a signal ended it, that is 128 plus the number of the signal, as shells report it.
pub fn exit_code(status: std::process::ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return Some(128 + signal);
    }
    status.code()
}

/// Resolve a program name typed by the user. Windows starts only `.exe` files by bare name,
/// but npm installs `npx`, `pnpm` and the like as `.cmd` files, so without an `.exe` this
/// returns the full path of the `.bat` or `.cmd`. `Command` runs those through cmd.exe with
/// every argument escaped, and fails if one cannot be. `path` is the child's own PATH, which
/// like in `Command` is searched before ours. Other platforms are unchanged.
#[cfg_attr(not(windows), allow(unused_variables))]
pub fn resolve_program<'a>(program: &'a str, path: Option<&OsStr>) -> Cow<'a, OsStr> {
    #[cfg(windows)]
    if Path::new(program).extension().is_none() {
        let inherited = std::env::var_os("PATH");
        let dirs: Vec<_> = if program.contains(['/', '\\']) {
            vec![Default::default()]
        } else {
            path.into_iter()
                .chain(inherited.as_deref())
                .flat_map(std::env::split_paths)
                .filter(|dir| !dir.as_os_str().is_empty())
                .collect()
        };
        let find = |extensions: &[&str]| {
            dirs.iter()
                .flat_map(|dir| extensions.iter().map(move |ext| dir.join(format!("{program}{ext}"))))
                // Not `is_file`: it cannot see app execution aliases such as python.exe.
                .find(|file| file.symlink_metadata().is_ok_and(|meta| !meta.is_dir()))
        };
        if find(&[".exe"]).is_none() {
            if let Some(shim) = find(&[".bat", ".cmd"]) {
                return Cow::Owned(shim.into_os_string());
            }
        }
    }
    Cow::Borrowed(OsStr::new(program))
}

/// Kill `pid` and its descendants: `taskkill /T` on Windows, the process group elsewhere
/// (children must have been started as group leaders).
#[cfg(windows)]
pub fn kill_process_tree(pid: u32) {
    use std::process::Stdio;
    let mut kill = command("taskkill");
    kill.args(["/T", "/F", "/PID", &pid.to_string()]);
    let _ = kill.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
}

/// Not with the program `kill`: small container images have none.
#[cfg(not(windows))]
pub fn kill_process_tree(pid: u32) {
    // It fails when the group has ended already.
    let _ = kill_process_group(pid);
}

/// Kill the group that `leader` leads or has led. After an error none of it got the signal.
///
/// macOS signals the processes that it finds in the group. One that is just being started is not among them, and would
/// go on alone. Its parent cannot end before it is there: so signal the group until none of it runs any more.
#[cfg(not(windows))]
pub fn kill_process_group(leader: u32) -> std::io::Result<()> {
    use rustix::process::{kill_process_group, Signal};
    let group = group_to_kill(leader).ok_or(std::io::ErrorKind::InvalidInput)?;
    kill_process_group(group, Signal::KILL)?;
    #[cfg(target_os = "macos")]
    {
        use std::time::{Duration, Instant};
        // The kernel may keep a process for longer. Whoever needs its end waits for it.
        let limit = Instant::now() + Duration::from_millis(500);
        while Instant::now() < limit {
            std::thread::sleep(Duration::from_millis(1));
            if kill_process_group(group, Signal::KILL).is_err() {
                break;
            }
        }
    }
    Ok(())
}

/// The group that `pid` leads. Not that of process 1: it would be every process that we may signal.
#[cfg(not(windows))]
fn group_to_kill(pid: u32) -> Option<rustix::process::Pid> {
    use rustix::process::Pid;
    i32::try_from(pid).ok().and_then(Pid::from_raw).filter(|group| *group != Pid::INIT)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Read},
        process::Stdio,
        time::{Duration, Instant},
    };

    #[test]
    fn a_killed_tree_has_no_process_left() {
        // Two processes that last for a minute and hold the pipe.
        #[cfg(windows)]
        let (mut parent, killed) = (command("cmd"), 1);
        #[cfg(windows)]
        parent.args(["/c", "echo started& ping -n 61 127.0.0.1"]);
        #[cfg(unix)]
        let (mut parent, killed) = (command("sh"), 128 + 9);
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut parent, 0).args(["-c", "sleep 60 & echo started; wait"]);

        let mut child = parent.stdout(Stdio::piped()).spawn().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        output.read_until(b'\n', &mut Vec::new()).unwrap();
        let start = Instant::now();
        kill_process_tree(child.id());
        // The pipe ends with the last process that holds it.
        output.read_to_end(&mut Vec::new()).unwrap();
        assert!(start.elapsed() < Duration::from_secs(30));
        assert_eq!(exit_code(child.wait().unwrap()), Some(killed));
    }

    #[cfg(unix)]
    #[test]
    fn a_process_that_is_just_being_started_is_killed_as_well() {
        // The signal comes while the shell starts one of them. One signal alone misses it in every fourth round.
        let script = "echo started; for i in 1 2 3 4 5 6 7 8 9; do sleep 60 & done; wait";
        for _ in 0..100 {
            let mut parent = command("sh");
            std::os::unix::process::CommandExt::process_group(&mut parent, 0).args(["-c", script]);
            let mut child = parent.stdout(Stdio::piped()).spawn().unwrap();
            let mut output = BufReader::new(child.stdout.take().unwrap());
            output.read_until(b'\n', &mut Vec::new()).unwrap();
            let start = Instant::now();
            kill_process_tree(child.id());
            output.read_to_end(&mut Vec::new()).unwrap();
            assert!(start.elapsed() < Duration::from_secs(30));
            child.wait().unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn no_number_stands_for_every_process() {
        for pid in [0, 1, u32::MAX] {
            assert_eq!(group_to_kill(pid), None, "{pid}");
            assert!(kill_process_group(pid).is_err(), "{pid}");
        }
        assert!(group_to_kill(2).is_some());
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use windows_sys::Win32::System::{
        Console::{GetConsoleProcessList, GetConsoleWindow},
        Threading::CREATE_SUSPENDED,
    };

    const CHILD: &str = "HARNESS_TEST_WINDOWLESS_CHILD";

    #[test]
    fn node_paths_normalize_only_verbatim_disk_and_unc() {
        for (from, to) in [
            (r"\\?\C:\目录\child.mjs", r"C:\目录\child.mjs"),
            (r"\\?\UNC\server\share\child.mjs", r"\\server\share\child.mjs"),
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
    fn a_bare_name_resolves_to_a_shim_only_when_there_is_no_exe() {
        let root = std::env::temp_dir().join(format!("harness-resolve-{}", std::process::id()));
        let (shims, exes) = (root.join("shims"), root.join("exes"));
        for (dir, files) in [
            // npm also installs an extensionless script for Unix shells.
            (&shims, &["tool", "tool.cmd", "both.cmd"][..]),
            (&exes, &["both.exe"][..]),
        ] {
            std::fs::create_dir_all(dir).unwrap();
            for file in files {
                std::fs::write(dir.join(file), "").unwrap();
            }
        }
        let path = std::env::join_paths([&shims, &exes]).unwrap();
        let resolve = |name: &str| resolve_program(name, Some(&path)).into_owned();
        let by_path = shims.join("tool").into_os_string().into_string().unwrap();
        let (bare, full) = (resolve("tool"), resolve(&by_path));
        let unchanged = ["both", "harness-no-such-tool", "tool.cmd", "tool.js", ""].map(|n| (n, resolve(n)));
        std::fs::remove_dir_all(&root).unwrap();

        assert_eq!(bare, shims.join("tool.cmd").into_os_string());
        assert_eq!(full, shims.join("tool.cmd").into_os_string());
        for (name, resolved) in unchanged {
            assert_eq!(resolved, OsStr::new(name));
        }
    }

    #[test]
    fn child_has_no_console_window() {
        if std::env::var_os(CHILD).is_some() {
            assert!(unsafe { GetConsoleWindow() }.is_null());
            // It does not share a console either: that one may have no window by chance.
            assert_eq!(unsafe { GetConsoleProcessList([0; 2].as_mut_ptr(), 2) }, 1);
            return;
        }
        let output = command(std::env::current_exe().unwrap())
            .args(["--exact", "windows_tests::child_has_no_console_window"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
    }
}
