//! Only logical ownership crosses the handoff. CDP connection/session ids,
//! DOM/AX references and JS objects belong to the old connection.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BrowserHandoff {
    owners: HashMap<String, Owner>,
    browser: Option<Tabs>,
    next_reference: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Owner {
    id: u64,
    approved: HashSet<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Tabs {
    pid: u32,
    headed: bool,
    owners: HashMap<String, u64>,
    allowed: HashMap<String, HashSet<String>>,
    active: HashMap<u64, String>,
    #[serde(default)]
    roots: HashMap<String, PathBuf>,
}

pub(super) fn snapshot(
    b: Option<&Browser>,
    named: &Mutex<HashMap<String, NamedOwner>>,
) -> BrowserHandoff {
    let owners = named
        .lock()
        .unwrap()
        .iter()
        .map(|(name, o)| {
            (
                name.clone(),
                Owner {
                    id: o.id,
                    approved: o.approved.lock().unwrap().clone(),
                },
            )
        })
        .collect();
    let browser = b.map(|b| {
        let e = b.cdp.events.lock().unwrap();
        Tabs {
            pid: b.process.pid(),
            headed: b.headed,
            active: b.active.clone(),
            owners: b
                .pages
                .iter()
                .map(|(id, p)| (id.clone(), p.owner))
                .collect(),
            allowed: b
                .pages
                .iter()
                .filter_map(|(id, p)| Some((id.clone(), e.allowed.get(&p.sid)?.clone())))
                .collect(),
            roots: b
                .pages
                .iter()
                .filter_map(|(id, p)| Some((id.clone(), e.roots.get(&p.sid)?.clone())))
                .collect(),
        }
    });
    BrowserHandoff {
        owners,
        browser,
        next_reference: REFERENCE_SEQ.load(Ordering::Relaxed),
    }
}

impl BrowserHandoff {
    /// Read the keeper's process identity without connecting to CDP or changing ownership.
    pub fn prepare(&self, keeper: Arc<dyn KeeperProcesses>) -> Result<()> {
        if let Some(tabs) = &self.browser {
            process::Process::reconnect(keeper, tabs.pid)?;
        }
        Ok(())
    }

    pub(super) fn restore_owners(&self, named: &Mutex<HashMap<String, NamedOwner>>) -> Result<()> {
        let mut registry = named.lock().unwrap();
        for (name, o) in &self.owners {
            let owner = registry.entry(name.clone()).or_insert_with(|| NamedOwner {
                id: o.id,
                lease: Weak::new(),
                approved: Arc::new(Mutex::new(o.approved.clone())),
            });
            if owner.id != o.id {
                return Err(format!(
                    "prepare browser owners before constructing runner {name}"
                ));
            }
            SESSION_SEQ.fetch_max(o.id + 1, Ordering::Relaxed);
        }
        REFERENCE_SEQ.fetch_max(self.next_reference, Ordering::Relaxed);
        Ok(())
    }
}

pub(super) async fn restore(
    state: &BrowserHandoff,
    profile: PathBuf,
    keeper: Arc<dyn KeeperProcesses>,
) -> Result<Option<Browser>> {
    let Some(tabs) = &state.browser else {
        return Ok(None);
    };
    let mut process = process::Process::reconnect(keeper, tabs.pid)?;
    let endpoint = process.endpoint(&profile).await?;
    // Use the cached endpoint; no spawn, no port-file deletion, no navigation.
    let cdp = Cdp::connect(&endpoint, tabs.allowed.clone(), tabs.roots.clone()).await?;
    reattach(tabs, process, profile, cdp).await.map(Some)
}

async fn reattach(
    tabs: &Tabs,
    process: process::Process,
    profile: PathBuf,
    cdp: Cdp,
) -> Result<Browser> {
    Browser::configure(&cdp).await?;
    let targets = cdp.call(None, "Target.getTargets", json!({})).await?;
    let live = targets["targetInfos"]
        .as_array()
        .ok_or("Target.getTargets omitted targetInfos")?;
    let mut b = Browser {
        cdp,
        process,
        profile,
        headed: tabs.headed,
        pages: Default::default(),
        active: Default::default(),
    };
    // Include a popup opened during the gap only if its opener chain leads to a known owner.
    // A standalone tab (including Chromium's bootstrap about:blank) is not a session's tab.
    let mut known = tabs.owners.clone();
    let mut domains = tabs.allowed.clone();
    loop {
        let count = known.len();
        for t in live.iter().filter(|t| t["type"] == "page") {
            let (Some(id), Some(opener)) = (t["targetId"].as_str(), t["openerId"].as_str()) else {
                continue;
            };
            if !known.contains_key(id) {
                if let Some(&owner) = known.get(opener) {
                    known.insert(id.to_string(), owner);
                    domains.insert(
                        id.to_string(),
                        domains.get(opener).cloned().unwrap_or_default(),
                    );
                }
            }
        }
        if known.len() == count {
            break;
        }
    }
    for t in live.iter().filter(|t| t["type"] == "page") {
        let Some(id) = t["targetId"].as_str() else {
            continue;
        };
        if let Some(&owner) = known.get(id) {
            let allowed = domains.remove(id).unwrap_or_default();
            let root = tabs.roots.get(id).map(|p| p.as_path());
            tokio::time::timeout(
                Duration::from_secs(5),
                b.attach(owner, id.to_owned(), &allowed, root),
            )
            .await
            .map_err(|_| format!("CDP did not attach retained tab {id}"))??;
        }
    }
    b.active = tabs
        .active
        .iter()
        .filter(|(owner, id)| b.pages.get(*id).is_some_and(|p| p.owner == **owner))
        .map(|(owner, id)| (*owner, id.clone()))
        .collect();
    Ok(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_process::keeper::{OutputChunk, OutputStream, ProcessStatus, SpawnProcess};
    use futures_util::{SinkExt, StreamExt};
    use std::io;
    use tokio_tungstenite::{tungstenite::protocol::Role, WebSocketStream};

    struct Existing;
    impl KeeperProcesses for Existing {
        fn spawn(&self, _: SpawnProcess) -> io::Result<ProcessStatus> {
            panic!("reconnect must not spawn")
        }
        fn status(&self, id: &str) -> io::Result<ProcessStatus> {
            assert_eq!(id, "browser");
            Ok(ProcessStatus {
                pid: 111,
                running: true,
                exit_code: None,
                timed_out: false,
                endpoint: Some("synthetic".into()),
            })
        }
        fn stop(&self, _: &str) -> io::Result<ProcessStatus> {
            panic!("detach must not stop Chromium")
        }
        fn forget(&self, _: &str) -> io::Result<()> {
            panic!("detach must not forget Chromium")
        }
        fn read(&self, _: &str, _: OutputStream, _: u64) -> io::Result<OutputChunk> {
            unreachable!()
        }
    }

    #[test]
    fn keeper_browser_old_brain_can_restore_after_pre_go_refusal() {
        let browser = BrowserService::new_with_keeper(
            PathBuf::from("unused-test-profile"),
            Duration::from_secs(60),
            Arc::new(Existing),
        );
        let session = browser.session_for("kept", true);
        session.approve(&["fixture.test".into()]);
        let snapshot = browser.detach_for_hot().unwrap();
        browser.restore_hot(snapshot).unwrap();
        let request = json!({"steps":[{"action":"open","url":"https://fixture.test/"}]});
        assert!(browser.session_for("kept", true).unapproved(&request).unwrap().is_empty());
        assert_eq!(browser.shutdown()["cleanup_complete"], true);
    }

    #[tokio::test]
    async fn keeper_browser_reconnect_rearms_cdp_and_reconciles_live_targets() {
        let allowed: HashSet<String> = ["example.test".to_string()].into();
        let tabs = Tabs {
            pid: 111,
            headed: false,
            owners: [("keep".into(), 3), ("closed".into(), 4)].into(),
            allowed: [("keep".into(), allowed.clone())].into(),
            active: [(3, "keep".into()), (4, "closed".into())].into(),
            roots: Default::default(),
        };
        let (client, server) = tokio::io::duplex(65536);
        let history = Arc::new(Mutex::new(Vec::new()));
        let trace = history.clone();
        let peer = tokio::spawn(async move {
            let mut wire = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
            let targets = json!([
                {"targetId":"popup","openerId":"keep","type":"page"},
                {"targetId":"keep","type":"page"},
                {"targetId":"unowned","type":"page"}
            ]);
            while let Some(Ok(msg)) = wire.next().await {
                let rec: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                trace.lock().unwrap().push(rec.clone());
                let result = match rec["method"].as_str().unwrap() {
                    "Target.setAutoAttach" => {
                        assert_eq!(
                            rec["params"],
                            json!({"autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true})
                        );
                        for t in targets.as_array().unwrap() {
                            let sid = format!("new-{}", t["targetId"].as_str().unwrap());
                            let event = json!({"method":"Target.attachedToTarget","params":{"targetInfo":t,"sessionId":sid}});
                            wire.send(event.to_string().into()).await.unwrap();
                        }
                        json!({})
                    }
                    "Target.getTargets" => json!({"targetInfos":targets}),
                    "Browser.close" | "Target.createTarget" | "Page.navigate" => {
                        panic!("restore mutated a tab")
                    }
                    _ => json!({}),
                };
                wire.send(json!({"id":rec["id"],"result":result}).to_string().into())
                    .await
                    .unwrap();
            }
        });
        let cdp = Cdp::with_socket(
            WebSocketStream::from_raw_socket(client, Role::Client, None).await,
            tabs.allowed.clone(),
            Default::default(),
        );
        let process = process::Process::reconnect(Arc::new(Existing), 111).unwrap();
        let b = reattach(&tabs, process, PathBuf::new(), cdp).await.unwrap();
        assert_eq!(b.process.pid(), 111);
        assert_eq!(b.pages.len(), 2);
        assert_eq!(b.pages["keep"].sid, "new-keep");
        assert!(b.pages["keep"].refs.is_empty());
        assert_eq!(b.pages["popup"].owner, 3);
        assert_eq!(b.active.get(&3).unwrap(), "keep");
        assert!(!b.active.contains_key(&4));
        {
            let e = b.cdp.events.lock().unwrap();
            assert_eq!(e.allowed["new-keep"], allowed);
            assert_eq!(e.allowed["new-popup"], allowed);
            assert!(e.allowed["new-unowned"].is_empty());
        }
        {
            let trace = history.lock().unwrap();
            let pos = |name: &str| trace.iter().position(|r| r["method"] == name).unwrap();
            assert!(pos("Target.setAutoAttach") < pos("Target.getTargets"));
            for sid in ["new-keep", "new-popup"] {
                let calls: Vec<_> = trace
                    .iter()
                    .filter(|r| r["sessionId"] == sid)
                    .map(|r| r["method"].as_str().unwrap())
                    .collect();
                assert!(
                    calls.iter().position(|&m| m == "Fetch.enable").unwrap()
                        < calls
                            .iter()
                            .position(|&m| m == "Runtime.runIfWaitingForDebugger")
                            .unwrap()
                );
            }
        }
        drop(b);
        peer.abort();
    }

    #[test]
    fn keeper_browser_restores_named_owner_and_domain_approvals_before_session_use() {
        let dir = tempfile::tempdir().unwrap();
        let service = || {
            BrowserService::new_with_keeper(
                dir.path().into(),
                Duration::from_secs(30),
                Arc::new(Existing),
            )
        };
        let old = service();
        let session = old.session_for("main", true);
        let owner = session.lease.id;
        session.approve(&["approved.test".into(), "localhost:5173".into()]);
        let handoff = old.detach_for_hot().unwrap();
        drop(session);
        let new = service();
        new.prepare_hot(&handoff).unwrap();
        // An actor may assemble its runner before GO, without connecting to Chromium.
        let staged = new.session_for("main", true);
        assert_eq!(staged.lease.id, owner);
        new.restore_hot(serde_json::from_value(serde_json::to_value(handoff).unwrap()).unwrap())
            .unwrap();
        let resumed = new.session_for("main", true);
        let other = new.session_for("unrelated", true);
        let args = json!({"steps":[{"action":"open","url":"https://approved.test"},{"action":"open","url":"http://localhost:5173"}]});
        assert_eq!(owner, resumed.lease.id);
        assert_ne!(owner, other.lease.id);
        assert!(resumed.unapproved(&args).unwrap().is_empty());
        assert_eq!(
            other.unapproved(&args).unwrap(),
            ["approved.test", "localhost:5173"]
        );
        assert_eq!(new.shutdown()["cleanup_complete"], true);
    }
}
