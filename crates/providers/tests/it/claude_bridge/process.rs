//! The real process of the bridge.

use std::io::{BufRead, BufReader};
use std::time::{Duration, Instant};

use harness_providers::claude_bridge::{resolve_node_bin, ClaudeBridgeRunner, SystemClaudeBridgeRunner};

use crate::support::temp_dir::TempDir;

/// The bridge starts the Claude program. That one must not go on working, and costing money, without its bridge.
#[test]
fn a_kill_ends_the_bridge_and_every_process_it_started() {
    let folder = TempDir::new();
    let script = folder.join("main.mjs");
    // On Windows, node takes a child along when it ends, unless the child is detached.
    let source = "import { spawn } from 'node:child_process';
        const options = { stdio: 'ignore', detached: process.platform === 'win32' };
        const child = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], options);
        console.log(process.pid + ' ' + child.pid);
        setInterval(() => {}, 1000);";
    std::fs::write(&script, source).unwrap();
    let node = resolve_node_bin(None);
    for started in [
        SystemClaudeBridgeRunner.spawn(&node, &script, &folder, &[]),
        SystemClaudeBridgeRunner::spawn_keeper_owned(&node, &script, &folder, &[]),
    ] {
        let bridge = started.unwrap();
        let mut line = String::new();
        BufReader::new(bridge.stdout).read_line(&mut line).unwrap();
        let processes: Vec<u32> = line.split_whitespace().map(|pid| pid.parse().unwrap()).collect();
        assert_eq!(processes.len(), 2, "{line}");
        assert!(processes.iter().all(|pid| harness_tools::is_process_alive(*pid)));

        (bridge.kill)();
        let limit = Instant::now() + Duration::from_secs(30);
        while let Some(pid) = processes.iter().find(|pid| harness_tools::is_process_alive(**pid)) {
            assert!(Instant::now() < limit, "process {pid} of {processes:?} still runs");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
