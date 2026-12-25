//! The resident `agy` of each session. A turn takes it, talks to it and puts it back, so that the next turn neither
//! starts a program nor reads the conversation again.

mod process;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::{build_turn_argv, AgyCommandRunner};

pub(super) use process::spawn_system_resident;
pub use process::{ResidentStdin, SpawnedAgyResident};

/// How a resident was started. A turn that needs anything else gets a new one.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct ResidentLaunch {
    pub(super) bin: PathBuf,
    pub(super) cwd: PathBuf,
    pub(super) model: String,
    pub(super) agent: String,
    pub(super) conversation: Option<String>,
    pub(super) settings: String,
    pub(super) env: Vec<(String, String)>,
}

/// A resident that waits for a prompt.
pub(super) struct Ready {
    pub(super) process: SpawnedAgyResident,
    /// The conversation, as the process itself named it.
    pub(super) conversation: String,
}

pub(super) enum Resident {
    Starting(oneshot::Receiver<Result<Ready, String>>),
    Ready(Ready),
}

impl Resident {
    /// Waits until the process has named its conversation.
    pub(super) async fn ready(self) -> Result<Ready, String> {
        let ready = match self {
            Self::Ready(ready) => ready,
            Self::Starting(started) => started.await.map_err(|_| "AGY resident startup was dropped")??,
        };
        if ready.process.stdout.is_closed() {
            return Err("AGY resident exited before submission".to_owned());
        }
        Ok(ready)
    }
}

struct Entry {
    id: Arc<()>,
    launch: ResidentLaunch,
    /// Cancelled together with the entry: ends the start, or the turn that has the process.
    gone: CancellationToken,
    /// None while a turn has it.
    process: Option<Resident>,
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.gone.cancel();
    }
}

type Entries = HashMap<String, Entry>;

/// The residents of all sessions.
#[derive(Clone)]
pub(super) struct Residents {
    runner: Arc<dyn AgyCommandRunner>,
    start_limit: Duration,
    entries: Arc<Mutex<Entries>>,
}

impl Residents {
    pub(super) fn new(runner: Arc<dyn AgyCommandRunner>, start_limit: Duration) -> Self {
        Self { runner, start_limit, entries: Arc::default() }
    }

    /// Works after a panic too: a turn that panicked still gives up its place, and a second panic would end the program.
    fn entries(&self) -> MutexGuard<'_, Entries> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn sessions(&self) -> Vec<String> {
        self.entries().keys().cloned().collect()
    }

    pub(super) fn has(&self, session: &str) -> bool {
        self.entries().contains_key(session)
    }

    /// Ends the resident of a session. False when there was none.
    pub(super) fn end(&self, session: &str) -> bool {
        self.entries().remove(session).is_some()
    }

    /// Starts the resident again with another model, so that the next turn does not have to wait for it. A turn that
    /// has the process would be stopped.
    pub(super) fn prewarm_model(&self, session: &str, model: &str) {
        let mut entries = self.entries();
        if let Some(entry) = entries.get(session).filter(|entry| entry.launch.model != model) {
            let launch = ResidentLaunch { model: model.to_owned(), ..entry.launch.clone() };
            self.replace(&mut entries, session, launch);
        }
    }

    /// Takes the resident of a session. It is a new one when there is none or when it was started differently.
    pub(super) fn take(&self, session: &str, launch: ResidentLaunch) -> (Slot, Resident) {
        let mut entries = self.entries();
        if entries.get(session).is_none_or(|entry| entry.launch != launch || entry.process.is_none()) {
            self.replace(&mut entries, session, launch);
        }
        let entry = entries.get_mut(session).expect("started above if there was none");
        let process = entry.process.take().expect("started above if it was taken");
        let (session, id, gone) = (session.to_owned(), Arc::clone(&entry.id), entry.gone.clone());
        (Slot { residents: self.clone(), session, id, gone }, process)
    }

    /// The old process ends before the new one starts: both would write the same conversation.
    fn replace(&self, entries: &mut Entries, session: &str, launch: ResidentLaunch) {
        drop(entries.remove(session));
        entries.insert(session.to_owned(), self.start(launch));
    }

    fn start(&self, launch: ResidentLaunch) -> Entry {
        let gone = CancellationToken::new();
        let (tx, ready) = oneshot::channel();
        let (runner, limit, cancelled) = (Arc::clone(&self.runner), self.start_limit, gone.clone());
        let start = launch.clone();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = cancelled.cancelled() => {}
                started = tokio::time::timeout(limit, start_resident(runner, start)) => {
                    let _ = tx.send(started.unwrap_or_else(|_| Err("AGY resident startup timed out".to_owned())));
                }
            }
        });
        Entry { id: Arc::new(()), launch, gone, process: Some(Resident::Starting(ready)) }
    }
}

/// Starts the program and waits for its first line, which names the conversation.
async fn start_resident(runner: Arc<dyn AgyCommandRunner>, launch: ResidentLaunch) -> Result<Ready, String> {
    let expected = launch.conversation.clone();
    let (tx, spawned) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let process = build_turn_argv(&launch.model, &launch.agent, launch.conversation.as_deref(), &launch.settings)
            .and_then(|args| runner.spawn_resident(&launch.bin, &args, &launch.cwd, &launch.env));
        // The message owns the process: when nobody waits any more, dropping it ends the process.
        let _ = tx.send(process);
    });
    let mut process = spawned.await.map_err(|error| error.to_string())?.map_err(|error| error.to_string())?;
    let line = process.stdout.recv().await.ok_or("AGY exited before init")?;
    let init: Value = serde_json::from_str(&line).map_err(|error| error.to_string())?;
    if init["event"] != "init" {
        return Err("AGY did not send init".to_owned());
    }
    let id =
        init["conversation_id"].as_str().filter(|id| is_conversation_id(id)).ok_or("invalid init conversation ID")?;
    if expected.is_some_and(|expected| expected != id) {
        return Err("AGY did not resume expected conversation".to_owned());
    }
    Ok(Ready { process, conversation: id.to_owned() })
}

/// The id becomes a part of a path.
fn is_conversation_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The place of a resident as the turn that took it sees it. It is lost when the session ends or gets another resident.
pub(super) struct Slot {
    residents: Residents,
    session: String,
    id: Arc<()>,
    pub(super) gone: CancellationToken,
}

impl Slot {
    /// All entries, if the place still belongs to this turn.
    fn entries(&self) -> Option<MutexGuard<'_, Entries>> {
        let entries = self.residents.entries();
        entries.get(&self.session).is_some_and(|entry| Arc::ptr_eq(&entry.id, &self.id)).then_some(entries)
    }

    /// Gives up the place. The next turn starts a new resident.
    pub(super) fn clear(&self) {
        if let Some(mut entries) = self.entries() {
            entries.remove(&self.session);
        }
    }

    /// Notes which conversation the resident has. False when another session has the same one.
    pub(super) fn claim(&self, conversation: &str) -> bool {
        let Some(mut entries) = self.entries() else { return true };
        let taken = |(session, entry): (&String, &Entry)| {
            *session != self.session && entry.launch.conversation.as_deref() == Some(conversation)
        };
        if entries.iter().any(taken) {
            return false;
        }
        if let Some(entry) = entries.get_mut(&self.session) {
            entry.launch.conversation = Some(conversation.to_owned());
        }
        true
    }

    /// Puts the resident back for the next turn.
    pub(super) fn put_back(&self, ready: Ready) {
        if let Some(entry) = self.entries().as_mut().and_then(|entries| entries.get_mut(&self.session)) {
            entry.process = Some(Resident::Ready(ready));
        }
    }

    /// Starts a new resident for the next turn. The process of this one must have ended.
    pub(super) fn restart(&self) {
        if let Some(mut entries) = self.entries() {
            let launch = entries[&self.session].launch.clone();
            self.residents.replace(&mut entries, &self.session, launch);
        }
    }
}
