//! The token that ends a call: a flag, hooks that run at once, and a wait.

use super::*;

type Hook = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct CancelWaiters {
    next_id: u64,
    hooks: Vec<(u64, Hook)>,
}

struct CancelInner {
    pub(super) cancelled: AtomicBool,
    waiters: Mutex<CancelWaiters>,
    cv: Condvar,
}

/// Thread-safe cancellation token supporting instant abort hooks for active process trees.
#[derive(Clone)]
pub struct CancelToken {
    inner: Arc<CancelInner>,
    pub(crate) job_output: Option<JobOutputTail>,
    pub(crate) managed_bash: Option<JobId>,
    pub(super) execution: Option<JobExecution>,
    pub(super) parent_execution: Option<JobExecution>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CancelToken").field("cancelled", &self.is_cancelled()).finish()
    }
}

impl CancelToken {
    /// Create a new non-cancelled token.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CancelInner {
                cancelled: AtomicBool::new(false),
                waiters: Mutex::new(CancelWaiters::default()),
                cv: Condvar::new(),
            }),
            job_output: None,
            managed_bash: None,
            execution: None,
            parent_execution: None,
        }
    }

    pub fn with_job_output(mut self, tail: JobOutputTail, bash: Option<JobId>) -> Self {
        self.job_output = Some(tail);
        self.managed_bash = bash;
        self
    }

    pub(crate) fn nested(&self) -> Self {
        // The child has its own deadline/cancel hooks but follows the durable
        // ownership of the outer script, even when promotion races its launch.
        Self { job_output: self.job_output.clone(), parent_execution: self.execution.clone(), ..Self::new() }
    }

    pub fn with_job_execution(mut self, execution: JobExecution) -> Self {
        self.execution = Some(execution);
        self
    }

    pub(crate) fn start_job_execution(&self, deadline: Instant) -> Option<JobExecutionGuard> {
        Some(self.execution.as_ref()?.start_until(deadline))
    }

    /// Trigger cancellation and immediately invoke all registered abort hooks (idempotent).
    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::Release);
        let hooks: Vec<Hook> = {
            let mut guard = self.inner.waiters.lock().unwrap_or_else(|e| e.into_inner());
            guard.hooks.drain(..).map(|(_, h)| h).collect()
        };
        for hook in hooks {
            hook();
        }
        self.inner.cv.notify_all();
    }

    /// Return true if cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    /// Block until cancelled or timeout elapses; returns true if cancelled.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        if self.is_cancelled() {
            return true;
        }
        let guard = self.inner.waiters.lock().unwrap_or_else(|e| e.into_inner());
        let (_guard, res) = self
            .inner
            .cv
            .wait_timeout_while(guard, timeout, |_| !self.is_cancelled())
            .unwrap_or_else(|e| e.into_inner());
        !res.timed_out() || self.is_cancelled()
    }

    /// Completes when the token is cancelled. The wait can be given up at any time.
    pub async fn cancelled(&self) {
        let notify = Arc::new(tokio::sync::Notify::new());
        let hook = Arc::clone(&notify);
        // The permit of `notify_one` stays until somebody asks, so a cancel in between is not lost.
        let _guard = self.on_cancel(move || hook.notify_one());
        notify.notified().await;
    }

    /// Register an abort hook; if already cancelled, runs immediately and returns None.
    pub fn register_abort_hook(&self, hook: impl FnOnce() + Send + 'static) -> Option<u64> {
        let mut guard = self.inner.waiters.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_cancelled() {
            drop(guard);
            hook();
            return None;
        }
        guard.next_id += 1;
        let id = guard.next_id;
        guard.hooks.push((id, Box::new(hook)));
        Some(id)
    }

    /// Runs a hook when the token is cancelled, at once if it already is. The hook goes away with the guard.
    pub fn on_cancel(&self, hook: impl FnOnce() + Send + 'static) -> AbortHook {
        AbortHook { id: self.register_abort_hook(hook), token: self.clone() }
    }

    fn unregister_abort_hook(&self, hook_id: u64) {
        let mut guard = self.inner.waiters.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = guard.hooks.iter().position(|(id, _)| *id == hook_id) {
            let (_removed_id, _removed_hook) = guard.hooks.swap_remove(pos);
        }
    }
}

/// A hook on a token. It is gone when this guard is dropped.
#[must_use = "the hook goes away with its guard"]
pub struct AbortHook {
    token: CancelToken,
    id: Option<u64>,
}

impl Drop for AbortHook {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.token.unregister_abort_hook(id);
        }
    }
}
