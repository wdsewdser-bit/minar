//! Brain-side contract for keeper-owned processes. No tool or session state lives here.
use serde::{Deserialize, Serialize};
use std::{io, path::PathBuf};

#[derive(Debug, Serialize, Deserialize)]
pub struct SpawnProcess {
    pub id: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub windows_raw_arg: Option<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub output: ProcessOutput,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessOutput {
    Capture,
    Job {
        timeout_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        background: Option<ShellBackground>,
    },
    DuplexJob {
        timeout_ms: u64,
    },
    Browser {
        profile: PathBuf,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ShellBackground {
    pub root: PathBuf,
    pub session: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProcessStatus {
    pub pid: u32,
    pub running: bool,
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub timed_out: bool,
    pub endpoint: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputStream {
    Stdout,
    Stderr,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OutputChunk {
    /// The first returned byte. Greater than the requested offset if old bytes expired.
    pub start: u64,
    /// Resume at this offset. Empty reads do not advance it.
    pub end: u64,
    pub data: Vec<u8>,
    pub eof: bool,
}

pub trait KeeperProcesses: Send + Sync + 'static {
    fn spawn(&self, spec: SpawnProcess) -> io::Result<ProcessStatus>;
    fn status(&self, id: &str) -> io::Result<ProcessStatus>;
    fn read(&self, id: &str, stream: OutputStream, offset: u64) -> io::Result<OutputChunk>;
    fn write(&self, _id: &str, _bytes: &[u8]) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "keeper process has no stdin"))
    }
    fn stop(&self, id: &str) -> io::Result<ProcessStatus>;
    fn forget(&self, id: &str) -> io::Result<()>;
}
