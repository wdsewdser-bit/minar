//! The brain's side: every request goes to the keeper over a connection of its own.

use super::{CommandMessage, TextChunk};
use crate::hot;
use base64::{prelude::BASE64_STANDARD, Engine as _};
use harness_process::keeper::{KeeperProcesses, OutputChunk, OutputStream, ProcessStatus, SpawnProcess};
use serde_json::Value;
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
};

pub(crate) struct ProcessClient {
    endpoint: String,
    /// Whether the keeper has answered in base64. It may be older than this brain and know only lists of numbers.
    base64: AtomicBool,
}

impl ProcessClient {
    pub(crate) fn new(endpoint: String) -> Self {
        Self { endpoint, base64: AtomicBool::new(false) }
    }

    fn call<T: serde::de::DeserializeOwned>(&self, request: CommandMessage) -> io::Result<T> {
        static IPC: OnceLock<io::Result<tokio::runtime::Runtime>> = OnceLock::new();
        let rt = IPC
            .get_or_init(|| tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build())
            .as_ref()
            .map_err(|e| io::Error::other(e.to_string()))?;
        let endpoint = self.endpoint.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        rt.spawn(async move {
            let creates = matches!(request, CommandMessage::Spawn { .. });
            let limit = if creates { hot::SPAWN_LIMIT } else { hot::ANSWER_LIMIT };
            let _ = tx.send(hot::request_within(limit, &endpoint, &request).await);
        });
        let mut response = rx.recv().map_err(io::Error::other)??;
        Ok(serde_json::from_value(response["value"].take())?)
    }
}

impl KeeperProcesses for ProcessClient {
    fn spawn(&self, spec: SpawnProcess) -> io::Result<ProcessStatus> {
        self.call(CommandMessage::Spawn { spec })
    }
    fn status(&self, id: &str) -> io::Result<ProcessStatus> {
        self.call(CommandMessage::Status { id: id.into() })
    }
    fn read(&self, id: &str, stream: OutputStream, offset: u64) -> io::Result<OutputChunk> {
        let answer: Value = self.call(CommandMessage::Read { id: id.into(), stream, offset, base64: true })?;
        if answer["data"].is_string() {
            self.base64.store(true, Ordering::Relaxed);
        }
        output(answer)
    }
    fn write(&self, id: &str, bytes: &[u8]) -> io::Result<()> {
        let id = id.into();
        self.call(if self.base64.load(Ordering::Relaxed) {
            CommandMessage::Write { id, bytes: vec![], base64: Some(BASE64_STANDARD.encode(bytes)) }
        } else {
            CommandMessage::Write { id, bytes: bytes.into(), base64: None }
        })
    }
    fn stop(&self, id: &str) -> io::Result<ProcessStatus> {
        self.call(CommandMessage::Stop { id: id.into() })
    }
    fn forget(&self, id: &str) -> io::Result<()> {
        self.call(CommandMessage::Forget { id: id.into() })
    }
}

/// An older keeper answers with a list of numbers.
pub(super) fn output(answer: Value) -> io::Result<OutputChunk> {
    if answer["data"].is_string() {
        serde_json::from_value::<TextChunk>(answer)?.try_into()
    } else {
        Ok(serde_json::from_value(answer)?)
    }
}
