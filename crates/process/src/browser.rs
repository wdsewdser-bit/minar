//! The profile directory of a Chromium browser that this program starts for itself.
use std::{
    fs::File,
    io,
    path::Path,
    time::{Duration, Instant},
};

/// The stderr of the browser, inside its profile.
pub const LOG: &str = "browser-stderr.log";
/// Chromium writes its DevTools address here.
const ENDPOINT: &str = "DevToolsActivePort";
/// Chromium keeps this file open on Windows for as long as it uses the profile.
const LOCK: &str = "lockfile";

/// Wait until the browser that was just stopped has let go of `profile`, for at most `patience`. Returns whether it has.
///
/// Windows reports a process as gone slightly before it closes the files of that process. A new browser that finds
/// the lock file still open exits at once.
pub fn wait_until_free(profile: &Path, patience: Duration) -> bool {
    let deadline = Instant::now() + patience;
    // An open lock file cannot be removed. One that a power cut left behind can.
    while remove(&profile.join(LOCK)).is_err() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

/// Make `profile` ready for a new browser. Returns the file for its stderr.
pub fn prepare(profile: &Path) -> io::Result<File> {
    std::fs::create_dir_all(profile)?;
    // The previous browser leaves its address behind.
    remove(&profile.join(ENDPOINT))?;
    File::create(profile.join(LOG))
}

/// The DevTools address, once the browser has written all of it.
pub fn endpoint(profile: &Path) -> Option<String> {
    let text = std::fs::read_to_string(profile.join(ENDPOINT)).ok()?;
    let mut lines = text.lines();
    let port = lines.next()?.parse::<u16>().ok().filter(|port| *port != 0)?;
    let path = lines.next().filter(|path| path.starts_with("/devtools/browser/"))?;
    Some(format!("ws://127.0.0.1:{port}{path}"))
}

fn remove(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Profile(PathBuf);
    impl Profile {
        fn new(name: &str) -> Self {
            Self(std::env::temp_dir().join(format!("harness-{name}-{}", std::process::id())))
        }
    }
    impl Drop for Profile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn only_a_complete_address_of_the_new_browser_counts() {
        let profile = Profile::new("endpoint");
        prepare(&profile.0).unwrap();
        for incomplete in ["", "9222", "0\n/devtools/browser/a", "9222\n/devtools/page/a"] {
            std::fs::write(profile.0.join(ENDPOINT), incomplete).unwrap();
            assert_eq!(endpoint(&profile.0), None, "{incomplete:?}");
        }
        std::fs::write(profile.0.join(ENDPOINT), "9222\n/devtools/browser/a").unwrap();
        assert_eq!(endpoint(&profile.0).as_deref(), Some("ws://127.0.0.1:9222/devtools/browser/a"));

        prepare(&profile.0).unwrap();
        assert_eq!(endpoint(&profile.0), None);
    }

    #[cfg(windows)]
    #[test]
    fn a_new_browser_waits_until_the_previous_one_has_let_go() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        const FILE_SHARE_READ: u32 = 1;

        let profile = Profile::new("lock");
        prepare(&profile.0).unwrap();
        let lock = profile.0.join(LOCK);
        let held =
            File::options().write(true).create(true).truncate(true).share_mode(FILE_SHARE_READ).open(&lock).unwrap();
        assert!(!wait_until_free(&profile.0, Duration::ZERO), "a browser that is running keeps its lock");
        assert!(lock.exists());

        let released = AtomicBool::new(false);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                released.store(true, Ordering::SeqCst);
                drop(held);
            });
            assert!(wait_until_free(&profile.0, Duration::from_secs(60)));
            assert!(released.load(Ordering::SeqCst));
        });
    }
}
