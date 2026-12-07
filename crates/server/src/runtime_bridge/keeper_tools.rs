//! Ownership transfer at the existing hot boundary; the keeper itself never parses this manifest.
use harness_process::keeper::KeeperProcesses;
use super::*;
use harness_tools::{
    browser::{BrowserHandoff, BrowserService, BrowserSession},
    daemon::DaemonHandoff,
};
use std::time::Duration;

#[derive(Clone)]
pub(super) struct KeeperToolServices {
    process: Arc<dyn KeeperProcesses>,
    browser: BrowserService,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct KeeperToolHandoff {
    browser: BrowserHandoff,
    daemons: Vec<(String, DaemonHandoff)>,
}

impl ProviderRegistry {
    /// Must be configured before either cold runtime recovery or hot adopter assembly.
    pub fn set_keeper_processes(&self, process: Arc<dyn KeeperProcesses>) -> std::io::Result<()> {
        let profile = std::env::var_os("HARNESS_BROWSER_PROFILE")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .or_else(|| std::env::var_os("HOME"))
                    .map(|home| PathBuf::from(home).join(".harness/browser-profile"))
            })
            .ok_or_else(|| std::io::Error::other("no browser profile directory"))?;
        let browser = BrowserService::new_with_keeper(
            profile,
            Duration::from_secs(300),
            Arc::clone(&process),
        );
        *self.keeper_tools.lock().expect("keeper tools") =
            Some(KeeperToolServices { process, browser });
        Ok(())
    }

    pub(super) fn configure_keeper_tool_runner(&self, runner: &mut SessionToolRunner) {
        let Some(keeper) = self.keeper_tools.lock().expect("keeper tools").clone() else {
            return;
        };
        runner.browser = keeper
            .browser
            .session_for(&runner.session_id, runner.browser.enabled())
            .with_root(Some(runner.workspace_root.clone()));
        let gateway = runner.gateway.lock().expect("gateway");
        let daemon_jobs = gateway.daemons().set_keeper(keeper.process);
        gateway.jobs().set_keeper_daemons(daemon_jobs);
    }

    pub(super) fn browser_tool_session(
        &self,
        sid: &str,
        enabled: bool,
        root: PathBuf,
    ) -> BrowserSession {
        let keeper = self.keeper_tools.lock().expect("keeper tools").clone();
        let session = match keeper {
            Some(keeper) => keeper.browser.session_for(sid, enabled),
            None => BrowserService::global().session(enabled),
        };
        session.with_root(Some(root))
    }
}

impl RuntimeService {
    /// Run only after admission closes and in-flight browser/daemon operations settle.
    pub fn detach_keeper_tools(&self) -> std::result::Result<Option<KeeperToolHandoff>, String> {
        let Some(keeper) = self
            .registry
            .keeper_tools
            .lock()
            .expect("keeper tools")
            .clone()
        else {
            return Ok(None);
        };
        let runners = self.hot_sessions();
        let mut daemons = Vec::new();
        // Finish the CDP queue and disconnect the old brain before taking its daemon offsets.
        let browser = keeper.browser.detach_for_hot()?;
        for (sid, _, runner) in runners {
            let gateway = runner.gateway.lock().expect("gateway");
            if !gateway.daemons().list().is_empty() {
                let state = gateway
                    .daemons()
                    .detach_for_handoff()
                    .map_err(|e| e.to_string())?;
                daemons.push((sid, state));
            }
        }
        Ok(Some(KeeperToolHandoff { browser, daemons }))
    }

    /// Before staging actors, bind their stable browser owner IDs without connecting to CDP.
    pub fn prepare_keeper_tools_before_go(
        &self,
        handoff: &KeeperToolHandoff,
    ) -> std::result::Result<(), String> {
        let keeper = self
            .registry
            .keeper_tools
            .lock()
            .expect("keeper tools")
            .clone()
            .ok_or_else(|| "keeper tools were not configured".to_owned())?;
        for (_, daemon) in &handoff.daemons {
            daemon
                .prepare(keeper.process.as_ref())
                .map_err(|e| e.to_string())?;
        }
        handoff.browser.prepare(keeper.process.clone())?;
        keeper.browser.prepare_hot(&handoff.browser)
    }

    /// Resume CDP and the log watchers after GO; no process is spawned from this snapshot.
    pub fn restore_keeper_tools_after_go(
        &self,
        handoff: KeeperToolHandoff,
    ) -> std::result::Result<(), String> {
        let keeper = self
            .registry
            .keeper_tools
            .lock()
            .expect("keeper tools")
            .clone()
            .ok_or_else(|| "keeper tools were not configured".to_owned())?;
        keeper.browser.restore_hot(handoff.browser)?;
        let runners: HashMap<_, _> = self.hot_sessions().into_iter()
            .map(|(sid, _, runner)| (sid, runner)).collect();
        for (sid, state) in handoff.daemons {
            let runner = match runners.get(&sid) {
                Some(runner) => runner.clone(), // includes the original child dispatch actor
                None => {
                    self.ensure_session(&sid).map_err(|e| e.to_string())?;
                    self.sessions.lock().expect("sessions")[&sid].session_tool_runner.clone()
                }
            };
            runner
                .gateway
                .lock()
                .expect("gateway")
                .daemons()
                .attach_after_go(state)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}
