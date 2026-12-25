//! The real program as a client with a home of its own. It finds the server as on the computer of a user: on the
//! default port of this computer.

use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::watch;

/// Only a hang takes this long: a client waits up to a minute for a server that it started.
const LIMIT: Duration = Duration::from_secs(90);

pub struct Client {
    pub home: tempfile::TempDir,
    pub environment: HashMap<&'static str, String>,
}

/// A command that still runs.
pub struct Running {
    process: Child,
    input: Option<ChildStdin>,
    output: watch::Receiver<Vec<u8>>,
    notices: watch::Receiver<Vec<u8>>,
}

pub struct Ended {
    pub code: Option<i32>,
    /// What the user asked for, on stdout.
    pub output: String,
    /// What the command says about its work, on stderr.
    pub notices: String,
}

impl Client {
    pub fn new(port: u16) -> Self {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().to_str().unwrap().to_owned();
        Self { home, environment: HashMap::from([("HARNESS_HOME", path), ("HARNESS_PORT", port.to_string())]) }
    }

    pub fn start(&self, args: &[&str]) -> Running {
        let mut command = harness_process::command(env!("CARGO_BIN_EXE_harness"));
        command.args(args).current_dir(self.home.path());
        command.env_remove("HARNESS_URL").env_remove("HARNESS_CLI_TOKEN_FILE").envs(&self.environment);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut process = Command::from(command).kill_on_drop(true).spawn().expect("the program");
        Running {
            input: process.stdin.take(),
            output: collect(process.stdout.take().unwrap()),
            notices: collect(process.stderr.take().unwrap()),
            process,
        }
    }

    /// Runs a command to its end. It gets this as its whole input.
    pub async fn run(&self, args: &[&str], input: &str) -> Ended {
        let mut running = self.start(args);
        running.enter(input).await;
        running.end().await
    }
}

impl Running {
    pub async fn enter(&mut self, text: &str) {
        self.input.as_mut().unwrap().write_all(text.as_bytes()).await.unwrap();
    }

    /// Waits until the output has these words.
    pub async fn prints(&mut self, words: &str) {
        let found = appears(&mut self.output, words).await;
        assert!(found, "no {words:?} in the output:\n{}\nNotices:\n{}", text(&self.output), text(&self.notices));
    }

    /// Waits until the notices have these words.
    pub async fn says(&mut self, words: &str) {
        let found = appears(&mut self.notices, words).await;
        assert!(found, "no {words:?} in the notices:\n{}\nOutput:\n{}", text(&self.notices), text(&self.output));
    }

    /// Closes the input and waits for the end.
    pub async fn end(mut self) -> Ended {
        drop(self.input.take());
        let end = tokio::time::timeout(LIMIT, async {
            let status = self.process.wait().await.unwrap();
            while self.output.changed().await.is_ok() {}
            while self.notices.changed().await.is_ok() {}
            status
        })
        .await;
        let (output, notices) = (text(&self.output), text(&self.notices));
        let Ok(status) = end else { panic!("the command does not end:\n{notices}\nOutput:\n{output}") };
        Ended { code: status.code(), output, notices }
    }
}

impl Ended {
    /// The lines of a command that prints JSON.
    pub fn json(&self) -> Vec<Value> {
        self.output.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }
}

/// Everything that came through a pipe so far. The channel closes with the pipe.
fn collect(mut pipe: impl AsyncRead + Send + Unpin + 'static) -> watch::Receiver<Vec<u8>> {
    let (sender, seen) = watch::channel(Vec::new());
    tokio::spawn(async move {
        let mut part = [0; 4096];
        while let Ok(length @ 1..) = pipe.read(&mut part).await {
            sender.send_modify(|all| all.extend_from_slice(&part[..length]));
        }
    });
    seen
}

async fn appears(seen: &mut watch::Receiver<Vec<u8>>, words: &str) -> bool {
    let words = |all: &Vec<u8>| String::from_utf8_lossy(all).contains(words);
    tokio::time::timeout(LIMIT, seen.wait_for(words)).await.is_ok_and(|found| found.is_ok())
}

fn text(seen: &watch::Receiver<Vec<u8>>) -> String {
    String::from_utf8_lossy(&seen.borrow()).into_owned()
}
