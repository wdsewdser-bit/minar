//! Backends and tool runners that play a script and record what they are asked.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use futures_core::Stream;
use harness_runtime::actor::{BoxFuture, ModelStream};
use harness_runtime::{RuntimeBackend, SessionActorHandle, ToolExecResult, ToolRunner};
use harness_types::{
    CallId, HarnessFeatures, ModelEvent, PreparedRequest, ProviderError, RequestCapabilities, SessionId, Tier,
    TokenUsage,
};
use serde_json::Value;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::config::agy_claude_router;
use super::stored_config;
use crate::fake::FakeBackend;

fn single_chunk_stream(events: Vec<ModelEvent>) -> ModelStream {
    struct VecStream {
        items: VecDeque<ModelEvent>,
    }
    impl Stream for VecStream {
        type Item = Result<ModelEvent, ProviderError>;
        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            std::task::Poll::Ready(self.items.pop_front().map(Ok))
        }
    }
    Box::pin(VecStream { items: events.into() })
}

#[derive(Clone)]
pub(crate) struct ScriptedStep {
    pub(crate) events: Vec<ModelEvent>,
}

pub(crate) struct RecordingBackend {
    pub(crate) caps: RequestCapabilities,
    pub(crate) steps: Mutex<VecDeque<ScriptedStep>>,
    pub(crate) recorded_requests: Mutex<Vec<PreparedRequest>>,
}

impl RecordingBackend {
    pub(crate) fn new(caps: RequestCapabilities, steps: Vec<ScriptedStep>) -> Self {
        Self { caps, steps: Mutex::new(steps.into()), recorded_requests: Mutex::new(Vec::new()) }
    }

    pub(crate) fn requests(&self) -> Vec<PreparedRequest> {
        self.recorded_requests.lock().unwrap().clone()
    }
}

impl RuntimeBackend for RecordingBackend {
    fn capabilities(&self) -> RequestCapabilities {
        self.caps.clone()
    }

    fn run_step(
        &self,
        request: PreparedRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.recorded_requests.lock().unwrap().push(request);
        let step = self.steps.lock().unwrap().pop_front().unwrap_or(ScriptedStep {
            events: vec![
                ModelEvent::TextDelta { text: "default-ok".to_string() },
                ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
            ],
        });
        Box::pin(async move { Ok(single_chunk_stream(step.events)) })
    }
}

pub(crate) struct ScriptedToolRunner {
    pub(crate) results: Mutex<VecDeque<ToolExecResult>>,
}

impl ScriptedToolRunner {
    pub(crate) fn new(results: Vec<ToolExecResult>) -> Self {
        Self { results: Mutex::new(results.into()) }
    }
}

impl ToolRunner for ScriptedToolRunner {
    fn execute(
        &self,
        _call_id: CallId,
        _name: String,
        _input: Value,
        _cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        let res = self.results.lock().unwrap().pop_front().unwrap_or_else(|| ToolExecResult::ok_readonly("ok"));
        Box::pin(async move { res })
    }
}

pub(crate) fn usage_step(text: &str) -> ScriptedStep {
    ScriptedStep {
        events: vec![
            ModelEvent::TextDelta { text: text.to_string() },
            ModelEvent::Usage {
                usage: TokenUsage {
                    input_tokens: 10_000,
                    output_tokens: 9_000,
                    cache_read_tokens: 15_000,
                    cache_write_tokens: 5_000,
                    reasoning_tokens: None,
                    cache_write_known: true,
                    cache_write_5m_tokens: None,
                    cache_write_1h_tokens: None,
                    cache_write_30m_tokens: None,
                    cache_write_12h_tokens: None,
                    quota_bucket_id: None,
                },
            },
            ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
        ],
    }
}

pub(crate) fn spawn_actor<T: ToolRunner>(
    baseline_tier: Tier,
    features: HarnessFeatures,
    backend: Arc<FakeBackend>,
    tools: Arc<T>,
) -> SessionActorHandle {
    let mut cfg = stored_config(SessionId("sess-test".to_string()), features, agy_claude_router(baseline_tier));
    cfg.auto_retry_safety_block = true;
    SessionActorHandle::spawn(cfg, backend, tools).expect("spawn session actor")
}

/// A backend that also answers questions beside the main line.
pub(crate) struct ConsultBackend(pub(crate) FakeBackend);

impl RuntimeBackend for ConsultBackend {
    fn capabilities(&self) -> RequestCapabilities {
        self.0.capabilities()
    }

    fn run_shadow_consult(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.0.run_step(request, cancel)
    }

    fn run_step(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.0.run_step(request, cancel)
    }
}

/// A tool that tells when it runs and ends when the test says so. The first call returns `result`.
pub(crate) struct BarrierToolRunner {
    started: Arc<Notify>,
    release: Arc<Notify>,
    result: Mutex<Option<ToolExecResult>>,
}

impl BarrierToolRunner {
    pub(crate) fn new(started: Arc<Notify>, release: Arc<Notify>, result: ToolExecResult) -> Self {
        Self { started, release, result: Mutex::new(Some(result)) }
    }
}

impl ToolRunner for BarrierToolRunner {
    fn is_read_only_tool(&self, _name: &str, _input: &Value) -> bool {
        // One pair of signals and one result: calls must not overlap.
        false
    }

    fn execute(
        &self,
        _call_id: CallId,
        name: String,
        _input: Value,
        cancel: CancellationToken,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolExecResult> + Send + 'static>> {
        let started = Arc::clone(&self.started);
        let release = Arc::clone(&self.release);
        let scripted = self.result.lock().expect("result lock").take();
        Box::pin(async move {
            started.notify_one();
            tokio::select! {
                _ = cancel.cancelled() => ToolExecResult::ok_readonly(format!("cancelled:{name}")),
                _ = release.notified() => scripted.unwrap_or_else(|| ToolExecResult::ok_readonly(format!("ok:{name}"))),
            }
        })
    }
}
