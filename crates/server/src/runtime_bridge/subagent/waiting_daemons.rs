//! The daemons of the children that wait for an answer. Such a child has no run and so no tools that could hold them:
//! they run on here until its next run, or until nobody will answer any more.

use super::*;
use harness_tools::daemon::DaemonManager;
use harness_types::events::DaemonState;
use std::sync::MutexGuard;

type Waiting = HashMap<String, Arc<DaemonManager>>;

/// Whether the child ?1 comes from a dispatch of ?2: of the child ?3 if it is given, and after the event ?4 if it is
/// given. The members of a lead come from the dispatch of their lead.
const COMES_FROM_SQL: &str = "WITH RECURSIVE line(id, parent) AS (
        SELECT id, parent_session_id FROM session WHERE id=?1
        UNION ALL SELECT s.id, s.parent_session_id FROM session s JOIN line ON s.id=line.parent)
    SELECT EXISTS(SELECT 1 FROM line WHERE parent=?2 AND (?3 IS NULL OR id=?3) AND (?4 IS NULL OR ?4 < (
        SELECT MAX(seq) FROM event WHERE stream_id=?2 AND type='subagent.started'
            AND json_extract(payload_json,'$.child_id')=line.id)))";

pub(in crate::runtime_bridge) fn count_running(daemons: &DaemonManager) -> usize {
    daemons.list_session_daemons().iter().filter(|daemon| daemon.state == DaemonState::Running).count()
}

impl ProviderRegistry {
    fn waiting(&self) -> MutexGuard<'_, Waiting> {
        self.waiting_daemons.lock().expect("waiting daemons")
    }

    pub(in crate::runtime_bridge) fn waiting_daemons(&self) -> Waiting {
        self.waiting().clone()
    }

    pub(in crate::runtime_bridge) fn add_waiting_daemons(&self, child: &str, daemons: Arc<DaemonManager>) {
        self.waiting().insert(child.to_owned(), daemons);
    }

    /// For the end of a run. An AGY child in the foreground uses the tools of its parent, whose daemons go on anyway.
    pub(super) fn keep_daemons(&self, child: &str, report: &api::Report, runner: &SessionToolRunner) {
        if report.question().is_none() || runner.session_id != child {
            return;
        }
        let daemons = runner.gateway.lock().expect("gateway").share_daemons();
        if count_running(&daemons) > 0 {
            self.add_waiting_daemons(child, daemons);
        }
    }

    /// For the start of a run. Comes last: a run that cannot start leaves them where they are.
    pub(super) fn return_daemons(&self, runner: &SessionToolRunner) {
        let waiting = self.waiting().remove(&runner.session_id);
        if let Some(daemons) = waiting {
            runner.gateway.lock().expect("gateway").take_over_daemons(daemons);
        }
    }

    /// Ends the daemons of a waiting child and tells whether it had any. This waits for the processes: not for a
    /// runtime worker.
    pub(in crate::runtime_bridge) fn end_waiting_daemons(&self, child: &str) -> bool {
        let waiting = self.waiting().remove(child);
        // Letting go of them is not enough: a warm cache still holds the old tools of the child.
        waiting.inspect(|daemons| daemons.stop_all()).is_some()
    }

    /// The same for all waiting children that come from a dispatch of `parent`. `COMES_FROM_SQL` says which ones.
    pub(in crate::runtime_bridge) fn end_daemons_dispatched_by(
        &self,
        store: &Store,
        parent: &str,
        child: Option<&str>,
        after: Option<u64>,
    ) -> Result<bool> {
        let mut ended = false;
        for waiting in self.waiting_daemons().into_keys() {
            let theirs = store.read_with(|db| {
                Ok(db.query_row(COMES_FROM_SQL, (&waiting, parent, child, after), |row| row.get(0))?)
            })?;
            ended |= theirs && self.end_waiting_daemons(&waiting);
        }
        Ok(ended)
    }
}
