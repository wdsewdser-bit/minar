//! The real program as a server of its own, with all of its files below one directory.

use std::net::{SocketAddrV4, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::{local, ChildGuard};

/// Only a hang takes this long. Before it listens the server asks for the login of Claude Code and starts the bridge:
/// about 5 s on an idle computer.
const START_LIMIT: Duration = Duration::from_secs(60);

pub struct Program {
    pub port: u16,
    pub process: ChildGuard,
    root: PathBuf,
}

impl Program {
    /// `harness serve` with the directories auth and data below the root, once it listens on this computer.
    pub fn serve(root: &Path, port: u16, configure: impl FnOnce(&mut Command)) -> Self {
        let log = std::fs::File::create(root.join("serve.log")).unwrap();
        let mut command = harness_process::command(env!("CARGO_BIN_EXE_harness"));
        command.args(["serve", "--no-open", "--port", &port.to_string()]);
        command.arg("--auth-dir").arg(root.join("auth")).arg("--data-dir").arg(root.join("data"));
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(log);
        configure(&mut command);
        let process = ChildGuard(command.spawn().expect("the program"));
        let mut program = Self { port, process, root: root.to_owned() };
        program.listens_on(local(port));
        program
    }

    /// Waits until the server listens on this address.
    pub fn listens_on(&mut self, address: SocketAddrV4) {
        self.wait(&format!("listening on {address}"), |_| TcpStream::connect(address).is_ok());
    }

    /// Waits for these words in the log, and returns all of it.
    pub fn says(&mut self, words: &str) -> String {
        self.wait(words, |program| program.log().contains(words));
        self.log()
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.root.join("serve.log")).unwrap()
    }

    /// The key of the server. It counts on this computer only.
    pub fn key(&self) -> String {
        std::fs::read_to_string(self.root.join("auth/auth.key")).unwrap().trim().to_owned()
    }

    fn wait(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let started = Instant::now();
        while !done(self) {
            assert!(self.process.0.try_wait().unwrap().is_none(), "the server ended before {what}:\n{}", self.log());
            assert!(started.elapsed() < START_LIMIT, "the server did not come to {what}:\n{}", self.log());
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}
