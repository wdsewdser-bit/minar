//! The tools of a session behind one type: files, patches, commands, daemons, verification and stored output, with the
//! journal and the batch that the writes of a script belong to.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use harness_store::Store;
use harness_types::{HarnessFeatures, SessionId, WorkspaceId};

use crate::daemon::DaemonManager;
use crate::jobs::JobRegistry;
use crate::journal::ChangeJournal;
use crate::preflight::{PreflightChecker, SyntaxPreflightChecker};
use crate::ToolsError;

mod batch;
mod daemons;
mod dispatch;
mod evidence;
mod patch;
mod shell;
mod verify;
mod write;

pub use batch::{BatchOptions, BatchReport, KeeperBatch};
pub use shell::BashCall;
pub use verify::KeeperVerification;
pub use write::{write_lease, FileMutationResult};

use batch::ActiveBatch;
use write::KeptWrite;

/// The tools of a session in its workspace.
pub struct ToolGateway {
    pub(crate) workspace_root: PathBuf,
    pub(crate) store: Store,
    features: HarnessFeatures,
    journal: ChangeJournal,
    checker: Arc<dyn PreflightChecker>,
    write_lock: Arc<Mutex<()>>,
    active_batch: Option<ActiveBatch>,
    jobs: JobRegistry,
    daemons: Arc<DaemonManager>,
    pub(crate) attachment_session: Option<String>,
    pub(crate) fallback_attachment_session: Option<String>,
    browser: crate::browser::BrowserSession,
    pytest_bin: Option<String>,
    last_verify_result: Option<crate::targeted_verify::VerifyTargetsResult>,
    kept_writes: Arc<Mutex<VecDeque<KeptWrite>>>,
}

impl ToolGateway {
    /// Create a ToolGateway with the default Tier 1 checker.
    pub fn new(workspace_root: impl Into<PathBuf>, store: Store, features: HarnessFeatures) -> Self {
        Self::with_checker(workspace_root, store, features, Arc::new(SyntaxPreflightChecker::default()))
    }

    /// Create a ToolGateway with an injectable PreflightChecker.
    pub fn with_checker(
        workspace_root: impl Into<PathBuf>,
        store: Store,
        features: HarnessFeatures,
        checker: Arc<dyn PreflightChecker>,
    ) -> Self {
        let workspace_root = workspace_root.into();
        let browser_root = workspace_root.clone();
        let jobs = JobRegistry::new(Some(store.clone()));
        let daemons = DaemonManager::new(&workspace_root, Some(store.clone()));
        Self {
            workspace_root,
            store: store.clone(),
            browser: crate::browser::BrowserService::global()
                .session(features.enable_browser)
                .with_root(Some(browser_root)),
            features,
            journal: ChangeJournal::new(store),
            checker,
            write_lock: Arc::new(Mutex::new(())),
            active_batch: None,
            jobs,
            daemons: Arc::new(daemons),
            attachment_session: None,
            fallback_attachment_session: None,
            pytest_bin: None,
            last_verify_result: None,
            kept_writes: Default::default(),
        }
    }

    /// A keeper owns its Node exchange and batch, including journal indices. Keep
    /// the session's durable audit context, services and per-mutation write lease.
    pub fn fork_for_keeper(&self, features: HarnessFeatures) -> Self {
        Self {
            workspace_root: self.workspace_root.clone(),
            store: self.store.clone(),
            features,
            journal: self.journal.fork_empty(),
            checker: self.checker.clone(),
            write_lock: self.write_lock.clone(),
            active_batch: None,
            jobs: self.jobs.clone(),
            daemons: self.daemons.clone(),
            attachment_session: self.attachment_session.clone(),
            fallback_attachment_session: self.fallback_attachment_session.clone(),
            browser: self.browser.clone(),
            pytest_bin: self.pytest_bin.clone(),
            last_verify_result: self.last_verify_result.clone(),
            kept_writes: self.kept_writes.clone(),
        }
    }

    /// Attach an existing store workspace/session context.
    pub fn attach_session(&mut self, workspace_id: WorkspaceId, session_id: SessionId) {
        self.attachment_session = Some(session_id.to_string());
        self.journal.attach_session(workspace_id.clone(), session_id.clone());
        self.jobs.attach_session(session_id.clone(), None);
        self.daemons.attach_session(workspace_id, session_id, None);
    }

    pub fn set_fallback_attachment_session(&mut self, session_id: String) {
        self.fallback_attachment_session = Some(session_id);
    }

    /// Bootstrap default session rows in store and attach context.
    pub fn bootstrap_session(&mut self) -> Result<(WorkspaceId, SessionId), ToolsError> {
        let (ws_id, sess_id) = self.journal.bootstrap_default_session(&self.workspace_root)?;
        self.attachment_session = Some(sess_id.to_string());
        self.jobs.attach_session(sess_id.clone(), None);
        self.daemons.attach_session(ws_id.clone(), sess_id.clone(), None);
        Ok((ws_id, sess_id))
    }

    /// Clone before waiting on browser I/O; callers must release the gateway mutex.
    pub fn browser(&self) -> crate::browser::BrowserSession {
        self.browser.clone()
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Return active HarnessFeatures.
    pub fn features(&self) -> &HarnessFeatures {
        &self.features
    }

    /// Update active HarnessFeatures.
    pub fn set_features(&mut self, features: HarnessFeatures) {
        self.features = features;
    }

    /// Access the underlying ChangeJournal.
    pub fn journal(&self) -> &ChangeJournal {
        &self.journal
    }

    /// Clone the workspace write lock handle.
    pub fn write_lock(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.write_lock)
    }

    pub fn configure_background(&self, policy: crate::BackgroundOnSessionEnd, breakaway: bool) {
        self.jobs.configure_background(policy, breakaway);
        self.daemons.configure_background_breakaway(breakaway);
    }

    /// Access the managed JobRegistry.
    pub fn jobs(&self) -> &JobRegistry {
        &self.jobs
    }

    /// Access the managed DaemonManager.
    pub fn daemons(&self) -> &DaemonManager {
        &self.daemons
    }

    /// For the next gateway of the same session. The daemons end with the last one who holds them.
    pub fn share_daemons(&self) -> Arc<DaemonManager> {
        Arc::clone(&self.daemons)
    }

    /// Goes on with the daemons of an earlier gateway of this session. Those of this one end.
    pub fn take_over_daemons(&mut self, daemons: Arc<DaemonManager>) {
        daemons.configure_background_breakaway(self.daemons.background_breakaway());
        self.daemons = daemons;
    }

    /// Wire session wake notifier for jobs and daemons.
    pub fn set_job_wake_notify(&self, notify: Arc<tokio::sync::Notify>) {
        self.jobs.set_wake_notify(Arc::clone(&notify));
        self.daemons.set_wake_notify(notify);
    }
}

#[cfg(test)]
mod tests;
