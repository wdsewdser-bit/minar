//! Ends what a running child has registered, on every way out of its dispatch.

use super::*;
use std::sync::MutexGuard;

/// The registrations of a running child: its approvals, cache baseline, native sessions and list entries.
#[derive(Clone)]
pub(super) struct LiveChild {
    pub registry: Arc<ProviderRegistry>,
    pub id: String,
    pub parent_id: String,
    pub cancel: CancellationToken,
    /// Whoever cancels the child waits for this.
    pub done: CancellationToken,
    pub approvals: Option<Arc<PermissionManager>>,
    pub keep_cache: bool,
    pub resident: bool,
}

/// The entries of the other children stay correct when a panic interrupts the change of one.
fn lock<T>(list: &Mutex<T>) -> MutexGuard<'_, T> {
    list.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl LiveChild {
    fn handed_off(&self) -> bool {
        lock(&self.registry.subagent_runs)
            .get(&self.id)
            .and_then(|run| run.hot.as_ref())
            .is_some_and(|hot| hot.detached.load(Ordering::Acquire))
    }

    fn release(self) {
        // Comes last, and also after a panic in between.
        let _done = self.done.clone().drop_guard();
        self.cancel.cancel();
        if let Some(permissions) = &self.approvals {
            permissions.cancel_background_child(&self.id);
        }
        if let Some(n) = lock(&self.registry.cache_keepalive.subagents).get_mut(&self.parent_id) {
            *n = n.saturating_sub(1);
        }
        // Team cards never go back to ordinary idle protection. Only a resident
        // with an unfinished quota wait can keep its reusable baseline.
        let team_kind = self
            .registry
            .store()
            .and_then(|store| store.read_with(|db| harness_store::team::kind_for_card(db, &self.id)).ok().flatten());
        let quota_held = self.registry.child_quota_held(&self.id);
        let keep = match team_kind {
            Some(TeamKind::Resident) => quota_held && self.registry.child_has_reusable_cache(&self.id),
            Some(TeamKind::OneShot | TeamKind::Review) => false,
            Some(TeamKind::Lead) | None => !self.resident && (self.keep_cache || quota_held),
        };
        if !keep || !self.registry.finish_child_cache(&self.id) {
            self.registry.clear_child_cache(&self.id);
            self.registry.agy_mcp().unregister_session(&self.id);
            if let Some(b) = self.registry.claude_bridge() {
                b.close_session(&self.id);
            }
            if let Some(b) = self.registry.agy_bridge() {
                b.close_session(&self.id);
            }
        }
        lock(&self.registry.cache_keepalive.active_subagents).remove(&self.id);
        lock(&self.registry.subagent_runs).remove(&self.id);
    }
}

/// A finished dispatch calls `close`. A guard that is only dropped belongs to a dispatch that was cancelled, that
/// failed early or that panicked.
pub(super) struct ChildGuard {
    pub child: LiveChild,
    closed: bool,
}

impl ChildGuard {
    pub(super) fn new(child: LiveChild) -> Self {
        Self { child, closed: false }
    }

    /// A hot switch gave the child to the next server process, which ends it.
    pub(super) fn handed_off(&self) -> bool {
        self.child.handed_off()
    }

    pub(super) async fn close(mut self) {
        if self.handed_off() {
            return;
        }
        self.closed = true;
        let child = self.child.clone();
        off_worker(move || child.release()).await;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.closed || self.handed_off() {
            return;
        }
        self.child.cancel.cancel();
        // The rest waits for the database, and a second panic in it would end the whole server.
        let child = self.child.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(move || child.release())),
            Err(_) => child.release(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_bridge::w11_review_tests::Fixture;

    /// The guard is dropped while a panic unwinds, where a second panic would take the whole server down.
    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_child_ends_although_a_panic_left_a_lock_poisoned() {
        let f = Fixture::new();
        let parent = f.create();
        let registry = f.service.registry.clone();
        let done = CancellationToken::new();
        let guard = ChildGuard::new(LiveChild {
            registry: registry.clone(),
            id: "child".into(),
            parent_id: parent.clone(),
            cancel: CancellationToken::new(),
            done: done.clone(),
            approvals: None,
            keep_cache: false,
            resident: false,
        });
        registry.cache_keepalive.active_subagents.lock().unwrap().insert("child".into());
        registry.cache_keepalive.subagents.lock().unwrap().insert(parent.clone(), 1);
        let poison = registry.clone();
        let _ = std::thread::spawn(move || {
            let _held = poison.cache_keepalive.subagents.lock().unwrap();
            panic!("poison the lock");
        })
        .join();
        let dropped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(guard)));
        let ended = tokio::time::timeout(Duration::from_secs(5), done.cancelled()).await;
        registry.cache_keepalive.subagents.clear_poison();
        assert!(dropped.is_ok(), "dropping the guard panicked");
        assert!(ended.is_ok(), "nobody was told that the child ended");
        assert!(registry.cache_keepalive.active_subagents.lock().unwrap().is_empty());
        assert_eq!(registry.cache_keepalive.subagents.lock().unwrap()[&parent], 0);
    }

    /// The release reads the database, and every session shares the async workers.
    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_closed_child_is_released_before_its_parent_goes_on() {
        let f = Fixture::new();
        let parent = f.create();
        let registry = f.service.registry.clone();
        let (cancel, done) = (CancellationToken::new(), CancellationToken::new());
        registry.cache_keepalive.active_subagents.lock().unwrap().insert("child".into());
        registry.cache_keepalive.subagents.lock().unwrap().insert(parent.clone(), 2);
        let guard = ChildGuard::new(LiveChild {
            registry: registry.clone(),
            id: "child".into(),
            parent_id: parent.clone(),
            cancel: cancel.clone(),
            done: done.clone(),
            approvals: None,
            keep_cache: false,
            resident: false,
        });
        guard.close().await;
        assert!(cancel.is_cancelled() && done.is_cancelled());
        assert!(registry.cache_keepalive.active_subagents.lock().unwrap().is_empty());
        assert_eq!(registry.cache_keepalive.subagents.lock().unwrap()[&parent], 1, "released once");
    }
}
