#![cfg(windows)]

// No real server, token, API calls, or user working tree.
use serde_json::{json, Value};
use std::{io, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::windows::named_pipe::{ClientOptions, NamedPipeClient},
    process::Command,
};

async fn open(endpoint: &str, command: Value) -> io::Result<(BufReader<NamedPipeClient>, Value)> {
    let mut pipe = BufReader::new(ClientOptions::new().open(endpoint)?);
    pipe.get_mut()
        .write_all(format!("{command}\n").as_bytes())
        .await?;
    let mut line = String::new();
    pipe.read_line(&mut line).await?;
    Ok((pipe, serde_json::from_str(&line)?))
}

async fn ready(endpoint: &str) {
    loop {
        if let Ok((_, result)) = open(endpoint, json!({"op":"keeper_status"})).await {
            if result["ok"] == true {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn attach(endpoint: &str) -> BufReader<NamedPipeClient> {
    loop {
        if let Ok((pipe, result)) = open(
            endpoint,
            json!({"op":"bridge_attach","bridge_id":"fixture"}),
        )
        .await
        {
            if result["ok"] == true {
                return pipe;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn hot_keeper_named_pipe_reconnect_preserves_pid_and_job_kills_on_keeper_exit() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let fixture = dir.path().join("bridge.cjs");
        std::fs::write(
            &fixture,
            b"require('node:readline').createInterface({input:process.stdin}).on('line',()=>console.log(process.pid));",
        ).unwrap();
        let endpoint = format!(r"\\.\pipe\minar-keeper-process-test-{}", std::process::id());
        let mut keeper = Command::new(env!("CARGO_BIN_EXE_harness"))
            .args(["keeper", "run", &endpoint])
            .kill_on_drop(true)
            .spawn().unwrap();
        ready(&endpoint).await;
        let (_, spawned) = open(
            &endpoint,
            json!({"op":"bridge_spawn","bridge_id":"fixture","node_bin":"node",
                "script_path":fixture,"cwd":dir.path(),"env_vars":[]}),
        ).await.unwrap();
        assert_eq!(spawned["ok"], true, "{spawned}");
        let mut pid = 0;
        for _ in 0..2 {
            let mut pipe = attach(&endpoint).await;
            pipe.get_mut().write_all(b"pid\n").await.unwrap();
            let mut line = String::new();
            pipe.read_line(&mut line).await.unwrap();
            let observed = line.trim().parse().unwrap();
            if pid != 0 {
                assert_eq!(pid, observed);
            }
            pid = observed;
        }

        use windows_sys::Win32::{
            Foundation::{CloseHandle, WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::{OpenProcess, WaitForSingleObject},
        };
        // Synchronize only; no terminate rights. Kill the keeper itself, not its tree.
        let process = unsafe { OpenProcess(0x0010_0000, 0, pid) };
        assert!(!process.is_null(), "open synthetic Node process");
        assert_eq!(unsafe { WaitForSingleObject(process, 0) }, WAIT_TIMEOUT);
        let result = keeper.kill().await;
        let ended = unsafe { WaitForSingleObject(process, 5_000) };
        unsafe { CloseHandle(process) };
        result.unwrap();
        assert_eq!(ended, WAIT_OBJECT_0, "closing keeper Job should terminate Node");
    }).await.expect("keeper pipe fixture exceeded 30s");
}

#[tokio::test]
async fn hot_keeper_cold_brain_loss_reaps_node_before_replacement() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let fixture = dir.path().join("owner.cjs");
        std::fs::write(
            &fixture,
            b"console.log(process.pid);process.stdin.resume();",
        )
        .unwrap();
        let endpoint = format!(r"\\.\pipe\minar-keeper-cold-owner-{}", std::process::id());
        let mut keeper = Command::new(env!("CARGO_BIN_EXE_harness"))
            .args(["keeper", "run", &endpoint])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        ready(&endpoint).await;
        let (old, registered) = open(&endpoint, json!({"op":"brain_register_cold"}))
            .await
            .unwrap();
        assert_eq!(registered["ok"], true);
        let (_, spawned) = open(
            &endpoint,
            json!({"op":"bridge_spawn","bridge_id":"fixture",
            "node_bin":"node","script_path":fixture,"cwd":dir.path(),"env_vars":[]}),
        )
        .await
        .unwrap();
        assert_eq!(spawned["ok"], true);
        let mut pipe = attach(&endpoint).await;
        let mut pid = String::new();
        pipe.read_line(&mut pid).await.unwrap();
        use windows_sys::Win32::{
            Foundation::{CloseHandle, WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::{OpenProcess, WaitForSingleObject},
        };
        let node = unsafe { OpenProcess(0x0010_0000, 0, pid.trim().parse().unwrap()) };
        assert!(!node.is_null());
        let (_, refused) = open(&endpoint, json!({"op":"brain_register_cold"}))
            .await
            .unwrap();
        assert_eq!(refused["ok"], false);
        assert_eq!(unsafe { WaitForSingleObject(node, 0) }, WAIT_TIMEOUT);
        drop(old); // Simulate a cold brain disappearing while its bridge is still live.
        // Mio cancels the named-pipe client's pending overlapped read on drop.
        // Let Tokio service that IOCP completion, which relinquishes the last
        // pipe handle, while we wait for the keeper to observe EOF and stop Node.
        let node = node as usize;
        let ended = tokio::task::spawn_blocking(move || {
            let ended = unsafe { WaitForSingleObject(node as _, 5_000) };
            unsafe { CloseHandle(node as _) };
            ended
        })
        .await
        .unwrap();
        assert_eq!(ended, WAIT_OBJECT_0, "cold owner disconnect should terminate Node");
        drop(pipe);
        let _replacement = loop {
            if let Ok((owner, result)) = open(&endpoint, json!({"op":"brain_register_cold"})).await
            {
                if result["ok"] == true {
                    break owner;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let (_, gone) = open(
            &endpoint,
            json!({"op":"bridge_attach","bridge_id":"fixture"}),
        )
        .await
        .unwrap();
        assert_eq!(gone["ok"], false);
        assert_eq!(gone["error"], "unknown bridge");
        keeper.kill().await.unwrap();
    })
    .await
    .expect("cold brain fixture exceeded 30s");
}
