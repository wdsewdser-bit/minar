//! What a fork over an API sends: its first window continues the prompt of its parent, the next ones have their own.

use std::fs;
use std::sync::Arc;

use harness_runtime::actor::{BoxFuture, ModelStream};
use harness_runtime::{
    reconstruct_session_context_from_events, RuntimeBackend, SessionActorConfig, SessionActorHandle, TurnRequest,
};
use harness_types::features::ContextLimits;
use harness_types::{
    ChannelKind, HarnessFeatures, PreparedRequest, ProviderError, ProviderId, RequestCapabilities, SessionId,
    WorkspaceId,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use crate::support::config::{one_provider_router, test_context_config};
use crate::support::open_store_with_session;
use crate::support::scripted::{RecordingBackend, ScriptedToolRunner};

struct Api(RecordingBackend);

impl RuntimeBackend for Api {
    fn capabilities(&self) -> RequestCapabilities {
        self.0.capabilities()
    }

    fn channel(&self, _: &SessionId, _: &ProviderId) -> Option<ChannelKind> {
        Some(ChannelKind::Responses)
    }

    fn run_step(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.0.run_step(request, cancel)
    }
}

fn tools(names: &[&str]) -> Value {
    let tools: Vec<_> = names.iter().map(|name| json!({"name": name, "description": "A tool."})).collect();
    json!({"mode": "compact_2", "tools": tools})
}

/// The request of a fork of a session with the prompt `parent`, in its window of this number.
async fn request_of_a_fork(parent: &(Vec<String>, Value), window: u64) -> PreparedRequest {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let (sid, workspace) = (SessionId::new("fork"), WorkspaceId::new("workspace"));
    let store = open_store_with_session(tmp.path(), &root, &sid, &workspace);
    let mut config = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
        .with_store(store.clone())
        .with_workspace(workspace, root)
        .with_context_config(test_context_config(200_000, ContextLimits::default()))
        .with_in_turn_rollovers(12, Some(parent.clone()), tools(&["read"]));
    if window > 1 {
        let mut state = reconstruct_session_context_from_events(&store, &sid).unwrap();
        state.tower_state.epoch_no = window;
        config = config.with_reconstructed_context(state);
    }
    let backend = Arc::new(Api(RecordingBackend::new(RequestCapabilities::native_api(200_000), Vec::new())));
    let actor =
        SessionActorHandle::spawn(config, backend.clone(), Arc::new(ScriptedToolRunner::new(Vec::new()))).unwrap();
    actor.submit_turn(TurnRequest::new("look")).await.unwrap();
    actor.shutdown().await.unwrap();
    store.shutdown().unwrap();
    backend.0.requests().pop().unwrap()
}

#[tokio::test]
async fn the_first_window_of_a_fork_has_every_tool_of_its_parent() {
    // Only the parent may deploy. Without this tool in the list the fork would not share its cache.
    let layers = ["instructions", "project", "context"].map(str::to_owned).to_vec();
    let parent = (layers, tools(&["run_code", "deploy_hot", "job"]));
    let request = request_of_a_fork(&parent, 1).await;
    assert_eq!((request.system_layers, request.tools_schema), parent);
}

#[tokio::test]
async fn a_fork_that_goes_on_in_another_process_keeps_the_prompt_of_its_later_window() {
    let layers = ["instructions", "project", "context"].map(str::to_owned).to_vec();
    let request = request_of_a_fork(&(layers.clone(), tools(&["run_code"])), 2).await;
    assert!(request.system_layers.iter().all(|layer| !layers.contains(layer)), "{:?}", request.system_layers);
    assert_eq!(request.tools_schema, tools(&["read"]));
}
