//! A gateway on a temporary workspace with a program that starts another one.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use harness_store::{Store, StoreConfig};
use harness_tools::{is_process_alive, BashOptions, BashResult, ProcessControlHooks, ToolGateway};
use harness_types::{HarnessFeatures, ManualClock};
use tempfile::TempDir;

/// Starts a second process, which writes its number to the file "pid" and runs until there is a file `stop`. The first one
/// ends after the second, or with a number as its argument, which is its exit code, as soon as the second runs. With
/// `detach` the second is no descendant of the first and keeps the output open.
///
/// On Windows node ends with itself every child that is not detached, so only a detached one shows what our side does.
const TREE: &str = "
const fs = require('node:fs');
const [node, file, task] = process.argv;
const start = (task, options) => require('node:child_process').spawn(node, [file, task], options);
const when = (name, then) => {
    const timer = setInterval(() => { if (fs.existsSync(name)) { clearInterval(timer); then(); } }, 10);
};
if (task === 'second') {
    fs.writeFileSync('pid.tmp', String(process.pid));
    fs.renameSync('pid.tmp', 'pid');
    when('stop', () => process.exit());
    setTimeout(() => process.exit(), 60000);
} else if (task === 'between') {
    start('second', { stdio: 'inherit', detached: true }).unref();
} else {
    console.log('up');
    process.on('exit', () => console.log('down'));
    if (task === 'detach') {
        start('between', { stdio: 'inherit' });
        when('stop', () => process.exit());
    } else {
        start('second', { stdio: 'ignore', detached: process.platform === 'win32' });
        if (task) when('pid', () => process.exit(Number(task)));
    }
}
";

/// Long enough for a busy machine, and half as long as the second process runs when nothing stops it.
const LIMIT: Duration = Duration::from_secs(30);

pub(super) fn wait_for(what: &str, mut check: impl FnMut() -> bool) {
    let end = Instant::now() + LIMIT;
    while !check() {
        assert!(Instant::now() < end, "still waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

pub(super) fn ends(pid: u32) {
    wait_for("the end of a process", || !is_process_alive(pid));
}

/// A clock that only the test moves, and options with a limit by this clock.
pub(super) fn limited(millis: u64) -> (Arc<ManualClock>, BashOptions) {
    let clock = Arc::new(ManualClock::new(0));
    let hooks = ProcessControlHooks { clock: clock.clone(), ..ProcessControlHooks::default() };
    (clock, BashOptions { timeout_ms: Some(millis), hooks, ..BashOptions::default() })
}

pub(super) struct Commands {
    pub(super) gateway: ToolGateway,
    pub(super) store: Store,
    pub(super) workspace: PathBuf,
    // Last, so that the store is closed before its directory goes.
    pub(super) dir: TempDir,
}

impl Commands {
    pub(super) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("tree.cjs"), TREE).unwrap();
        let store = Store::open(StoreConfig::new(dir.path().join("store"))).unwrap();
        let gateway = ToolGateway::new(&workspace, store.clone(), HarnessFeatures::default());
        Self { gateway, store, workspace, dir }
    }

    pub(super) fn bash(&mut self, command: &str) -> BashResult {
        self.gateway.bash(command, BashOptions::default()).unwrap()
    }

    /// The number of the second process of `tree.cjs`, once it runs.
    pub(super) fn second(&self) -> u32 {
        let file = self.workspace.join("pid");
        wait_for("the second process", || file.exists());
        fs::read_to_string(file).unwrap().parse().unwrap()
    }

    /// Runs "tree.cjs" and calls `end` as soon as both of its processes run. Returns the number of the second as well.
    pub(super) fn interrupted(&mut self, options: BashOptions, end: impl FnOnce()) -> (BashResult, u32) {
        let file = self.workspace.join("pid");
        let _ = fs::remove_file(&file);
        let gateway = &mut self.gateway;
        thread::scope(|scope| {
            let command = scope.spawn(|| gateway.bash("node tree.cjs", options).unwrap());
            let deadline = Instant::now() + LIMIT;
            while !file.exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            let second = fs::read_to_string(&file).ok().map(|pid| pid.parse().unwrap());
            let ran = second.is_some_and(is_process_alive);
            // Before any assertion: the command would not end without it.
            end();
            let result = command.join().unwrap();
            assert!(ran, "the second process did not run: {result:?}");
            (result, second.unwrap())
        })
    }

    /// Lets every second process end by itself.
    pub(super) fn stop(&self) {
        fs::write(self.workspace.join("stop"), "").unwrap();
    }
}

impl Drop for Commands {
    fn drop(&mut self) {
        self.stop();
        if let Ok(second) = fs::read_to_string(self.workspace.join("pid")) {
            let deadline = Instant::now() + LIMIT;
            while second.parse().is_ok_and(is_process_alive) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}
