//! Fixtures shared by the runtime tests.
#![allow(dead_code, reason = "every test program uses its own part of this module")]

use std::cell::RefCell;
use std::path::Path;
use std::sync::Arc;

use harness_runtime::{SessionActorConfig, TierRouterConfig};
use harness_store::{CreateSessionRequest, Store, StoreConfig};
use harness_types::{EventId, HarnessFeatures, SessionId, Tier, WorkspaceId};
use serde_json::json;
use tempfile::TempDir;

/// A store that goes away together with its directory.
struct TempStore {
    store: Arc<Store>,
    _dir: TempDir,
}

impl Drop for TempStore {
    fn drop(&mut self) {
        // Windows cannot delete the directory while the database is open.
        let _ = self.store.shutdown();
    }
}

thread_local! {
    /// libtest runs each test on a thread of its own, so the stores of a test close when it ends,
    /// after its actors are gone.
    static STORES: RefCell<Vec<TempStore>> = const { RefCell::new(Vec::new()) };
}

/// The configuration of an actor whose session exists in a store of its own.
pub fn stored_config(session: SessionId, features: HarnessFeatures, router: TierRouterConfig) -> SessionActorConfig {
    let workspace = WorkspaceId::new("workspace");
    let store = temp_store(&workspace);
    add_session(&store, &session, &workspace);
    SessionActorConfig::new(session, features, router).with_store(store)
}

/// A store with one workspace and no session. It closes when the test ends.
pub fn temp_store(workspace_id: &WorkspaceId) -> Arc<Store> {
    let dir = TempDir::new().expect("temporary store directory");
    let store = open_store(dir.path(), dir.path(), workspace_id);
    STORES.with_borrow_mut(|stores| stores.push(TempStore { store: Arc::clone(&store), _dir: dir }));
    store
}

/// Opens a store below `root` that holds one session of the workspace at `workspace_path`.
pub fn open_store_with_session(
    root: &Path,
    workspace_path: &Path,
    session_id: &SessionId,
    workspace_id: &WorkspaceId,
) -> Arc<Store> {
    let store = open_store(root, workspace_path, workspace_id);
    add_session(&store, session_id, workspace_id);
    store
}

fn open_store(root: &Path, workspace_path: &Path, workspace_id: &WorkspaceId) -> Arc<Store> {
    let store = Arc::new(Store::open(StoreConfig::new(root.join("store"))).expect("open store"));
    let ws_id = workspace_id.clone();
    let ws_canon = workspace_path.to_string_lossy().to_string();
    store
        .write_with(move |tx, _| {
            tx.execute(
                "INSERT INTO workspace (id, path_display, path_key, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                (ws_id.as_str(), ws_canon.as_str(), ws_canon.as_str(), 1_700_000_000_000i64),
            )?;
            Ok(())
        })
        .expect("insert workspace");
    store
}

/// Adds a session to a workspace of the store.
pub fn add_session(store: &Store, session_id: &SessionId, workspace_id: &WorkspaceId) {
    store
        .create_session(CreateSessionRequest {
            session_id: session_id.clone(),
            workspace_id: workspace_id.clone(),
            title: "test session".to_string(),
            baseline_tier: Tier::Med,
            backend_id: "test-provider".to_string(),
            model_id: "claude-sonnet-4".to_string(),
            features_json: json!({}),
            policy_json: json!({}),
            settings_json: json!({}),
            created_at_ms: 1_700_000_000_100,
            event_id: EventId(format!("ev-created-{}", session_id.as_str())),
            command: None,
        })
        .expect("create session");
}
