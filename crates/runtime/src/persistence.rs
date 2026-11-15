//! Actor-owned, bounded persistence executor. No storage I/O runs on a Tokio worker.
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread::JoinHandle;

use tokio::sync::{mpsc, Notify};

use crate::actor::RuntimeError;
use crate::cache_guard::{CapabilityDowngradeStore, ModelChannelKey};

pub(crate) const CAPACITY: usize = 64;

pub(crate) enum Operation {
    Load,
    Write(ModelChannelKey),
    Clear(ModelChannelKey),
    ClearAll,
}

pub(crate) enum Dispatch {
    Run,
    Obsolete,
    Rejected(RuntimeError),
}

type Action = Box<dyn FnOnce(Dispatch) + Send>;
struct Work {
    action: Action,
    version: Option<(ModelChannelKey, u64, u64)>,
}

#[derive(Default)]
struct State {
    stopping: bool,
    all: u64,
    channels: BTreeMap<ModelChannelKey, u64>,
}

#[derive(Default)]
struct Completion {
    done: Mutex<bool>,
    wake: Condvar,
    async_wake: Notify,
}
impl Completion {
    fn wait(&self) {
        let mut done = self.done.lock().expect("completion");
        while !*done {
            done = self.wake.wait(done).expect("completion wait");
        }
    }
    async fn wait_async(&self) {
        loop {
            let wake = self.async_wake.notified();
            if *self.done.lock().expect("completion") {
                return;
            }
            wake.await;
        }
    }
}
struct CompleteOnExit(Arc<Completion>);
impl Drop for CompleteOnExit {
    fn drop(&mut self) {
        *self.0.done.lock().expect("completion") = true;
        self.0.wake.notify_all();
        self.0.async_wake.notify_one();
    }
}

// Reserve in Actor creation order, not OS thread scheduling order. Even a stopped
// successor must wait for its predecessor before releasing its own completion:
// otherwise A(blocked) -> B(stopped) -> C could let C overtake A.
static STORES: OnceLock<Mutex<HashMap<String, Weak<Completion>>>> = OnceLock::new();

pub(crate) struct PersistenceWorker {
    tx: Option<mpsc::Sender<Work>>,
    state: Arc<Mutex<State>>,
    completion: Arc<Completion>,
    thread: Option<JoinHandle<()>>,
}
impl PersistenceWorker {
    pub(crate) fn start(store: &Arc<dyn CapabilityDowngradeStore>) -> Result<Self, RuntimeError> {
        let identity = store
            .persistence_identity()
            .unwrap_or_else(|| format!("instance:{:p}", Arc::as_ptr(store)));
        let completion = Arc::new(Completion::default());
        let mut registry = STORES
            .get_or_init(Default::default)
            .lock()
            .expect("store registry");
        registry.retain(|_, v| v.strong_count() != 0);
        let predecessor = registry.get(&identity).and_then(Weak::upgrade);
        let (tx, mut rx) = mpsc::channel::<Work>(CAPACITY);
        let state = Arc::new(Mutex::new(State::default()));
        let thread_state = Arc::clone(&state);
        let finished = Arc::clone(&completion);
        let thread = std::thread::Builder::new()
            .name("capability-persistence".into())
            .spawn(move || {
                let _complete = CompleteOnExit(finished);
                if let Some(previous) = predecessor {
                    previous.wait();
                }
                while let Some(work) = rx.blocking_recv() {
                    // This lock is the dispatch/stop linearization point. An operation
                    // admitted here is in-flight, and cannot be forcibly cancelled.
                    let dispatch = {
                        let state = thread_state.lock().expect("persistence state");
                        if state.stopping {
                            Dispatch::Rejected(RuntimeError::ActorClosed)
                        } else if work.version.as_ref().is_some_and(|(key, all, channel)| {
                            *all != state.all || *channel != *state.channels.get(key).unwrap_or(&0)
                        }) {
                            Dispatch::Obsolete
                        } else {
                            Dispatch::Run
                        }
                    };
                    // A faulty injected store must not strand successors or the join.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        (work.action)(dispatch)
                    }));
                }
            })
            .map_err(|e| RuntimeError::DowngradeStoreIo(e.to_string()))?;
        registry.insert(identity, Arc::downgrade(&completion));
        Ok(Self {
            tx: Some(tx),
            state,
            completion,
            thread: Some(thread),
        })
    }

    pub(crate) fn available(&self) -> bool {
        self.tx.as_ref().is_some_and(|tx| tx.capacity() != 0)
    }

    pub(crate) fn enqueue(
        &self,
        operation: Operation,
        action: impl FnOnce(Dispatch) + Send + 'static,
    ) {
        let Some(tx) = &self.tx else {
            action(Dispatch::Rejected(RuntimeError::ActorClosed));
            return;
        };
        // Only the Actor produces jobs. Holding the state lock also prevents the
        // worker from observing a generation whose clear was not admitted.
        let mut state = self.state.lock().expect("persistence state");
        if state.stopping || tx.capacity() == 0 {
            let error = if state.stopping {
                RuntimeError::ActorClosed
            } else {
                RuntimeError::QueueFull { capacity: CAPACITY }
            };
            drop(state);
            action(Dispatch::Rejected(error));
            return;
        }
        let version = match operation {
            Operation::Load => None,
            Operation::Write(key) => {
                let channel = *state.channels.get(&key).unwrap_or(&0);
                Some((key, state.all, channel))
            }
            Operation::Clear(key) => {
                *state.channels.entry(key).or_default() += 1;
                None
            }
            Operation::ClearAll => {
                state.all += 1;
                state.channels.clear();
                None
            }
        };
        // Capacity cannot shrink: there is exactly one producer.
        if let Err(error) = tx.try_send(Work {
            action: Box::new(action),
            version,
        }) {
            drop(state);
            (error.into_inner().action)(Dispatch::Rejected(RuntimeError::ActorClosed));
        }
    }

    pub(crate) fn stop(&mut self) {
        self.state.lock().expect("persistence state").stopping = true;
        self.tx.take();
    }

    pub(crate) async fn join(&mut self) {
        self.completion.wait_async().await;
        if let Some(thread) = self.thread.take() {
            // Completion is signalled at thread exit, so this does not wait on I/O.
            let _ = thread.join();
        }
    }
}
impl Drop for PersistenceWorker {
    fn drop(&mut self) {
        self.stop();
        // If the runtime itself is torn down, the OS thread still owns completion
        // and its registry reservation. A new Actor cannot overtake it.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache_guard::FileCapabilityDowngradeStore;
    use harness_types::ProviderId;
    use std::time::Duration;
    use tokio::sync::oneshot;

    fn key(name: &str) -> ModelChannelKey {
        ModelChannelKey::new(ProviderId("test".into()), name)
    }
    fn spawn(path: &std::path::Path) -> PersistenceWorker {
        let store: Arc<dyn CapabilityDowngradeStore> =
            Arc::new(FileCapabilityDowngradeStore::new(path));
        PersistenceWorker::start(&store).expect("worker")
    }
    fn block(worker: &PersistenceWorker) -> (oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered, ready) = oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        worker.enqueue(Operation::Load, move |dispatch| {
            assert!(matches!(dispatch, Dispatch::Run));
            let _ = entered.send(());
            blocked
                .recv_timeout(Duration::from_secs(10))
                .expect("release worker");
        });
        (ready, release)
    }

    #[tokio::test]
    async fn generations_discard_old_writes_but_preserve_new_and_other_channels() {
        for all in [false, true] {
            let dir = tempfile::tempdir().expect("tempdir");
            let mut worker = spawn(&dir.path().join("state.json"));
            let (ready, release) = block(&worker);
            ready.await.expect("blocked");
            let seen = Arc::new(Mutex::new(Vec::new()));
            for (name, operation) in [
                ("old_a", Operation::Write(key("a"))),
                ("old_b", Operation::Write(key("b"))),
                (
                    "clear",
                    if all {
                        Operation::ClearAll
                    } else {
                        Operation::Clear(key("a"))
                    },
                ),
                ("new_a", Operation::Write(key("a"))),
            ] {
                let seen = Arc::clone(&seen);
                worker.enqueue(operation, move |dispatch| {
                    seen.lock().expect("seen").push((
                        name,
                        match dispatch {
                            Dispatch::Run => "run",
                            Dispatch::Obsolete => "obsolete",
                            Dispatch::Rejected(_) => "rejected",
                        },
                    ));
                });
            }
            let (done, complete) = oneshot::channel();
            worker.enqueue(Operation::Load, move |_| {
                let _ = done.send(());
            });
            release.send(()).expect("release");
            complete.await.expect("complete");
            worker.stop();
            worker.join().await;
            assert_eq!(
                *seen.lock().expect("seen"),
                vec![
                    ("old_a", "obsolete"),
                    ("old_b", if all { "obsolete" } else { "run" }),
                    ("clear", "run"),
                    ("new_a", "run"),
                ]
            );
        }
    }

    #[tokio::test]
    async fn full_storage_queue_rejects_clear_without_invalidating_admitted_writes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut worker = spawn(&dir.path().join("state.json"));
        let (ready, release) = block(&worker);
        ready.await.expect("blocked");
        let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (done, complete) = oneshot::channel();
        let mut done = Some(done);
        for i in 0..CAPACITY {
            let ran = Arc::clone(&ran);
            let done = if i == CAPACITY - 1 { done.take() } else { None };
            worker.enqueue(Operation::Write(key("a")), move |dispatch| {
                assert!(matches!(dispatch, Dispatch::Run));
                ran.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if let Some(done) = done {
                    let _ = done.send(());
                }
            });
        }
        let (rejected, rejection) = oneshot::channel();
        worker.enqueue(Operation::Clear(key("a")), move |dispatch| {
            assert!(matches!(
                dispatch,
                Dispatch::Rejected(RuntimeError::QueueFull { capacity: CAPACITY })
            ));
            let _ = rejected.send(());
        });
        rejection.await.expect("queue rejection");
        release.send(()).expect("release");
        complete.await.expect("complete");
        worker.stop();
        worker.join().await;
        assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), CAPACITY);
    }

    #[tokio::test]
    async fn stopped_waiting_successor_cannot_break_same_path_ownership_chain() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.json");
        let mut first = spawn(&path);
        let (ready, release) = block(&first);
        ready.await.expect("blocked");
        first.stop();
        let mut second = spawn(&path);
        let (second_result, second_reply) = oneshot::channel();
        second.enqueue(Operation::Load, move |dispatch| {
            assert!(matches!(
                dispatch,
                Dispatch::Rejected(RuntimeError::ActorClosed)
            ));
            let _ = second_result.send(());
        });
        second.stop();
        let mut third = spawn(&path);
        let (started, mut started_reply) = oneshot::channel();
        third.enqueue(Operation::Load, move |dispatch| {
            assert!(matches!(dispatch, Dispatch::Run));
            let _ = started.send(());
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(40), &mut started_reply)
                .await
                .is_err()
        );
        release.send(()).expect("release");
        first.join().await;
        second.join().await;
        second_reply.await.expect("second rejected");
        started_reply.await.expect("third started");
        third.stop();
        third.join().await;
    }
}
