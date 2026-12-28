//! A model that plays recorded answers and keeps every request that it gets.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use futures_util::stream;
use harness_providers::{BoxFuture, ModelStream, RequestProvider};
use harness_types::{
    ids::CallId, ModelEvent, PreparedRequest, ProviderError, RequestCapabilities, SquashStrategy, TokenUsage,
    WireRequest,
};
use serde_json::Value;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// The events of one answer, with a pause between any two of them.
struct Script {
    events: Vec<ModelEvent>,
    pause: Duration,
    /// What comes after the first event waits for this.
    gate: Option<oneshot::Receiver<()>>,
}

impl Script {
    fn text(chunks: &[&str], pause: Duration) -> Self {
        let mut events: Vec<_> = chunks.iter().map(|text| ModelEvent::TextDelta { text: (*text).to_owned() }).collect();
        events.push(ModelEvent::Finished { finish_reason: "stop".to_owned(), native_finish_reason: None });
        Self { events, pause, gate: None }
    }

    /// An answer as a real provider ends it.
    fn answer(chunks: &[&str]) -> Self {
        let mut script = Self::text(chunks, Duration::from_millis(45));
        script.events.pop();
        script.events.push(FakeModel::usage_event());
        script.events.push(ModelEvent::Finished {
            finish_reason: "stop".to_owned(),
            native_finish_reason: Some("end_turn".to_owned()),
        });
        script
    }

    fn play(self) -> ModelStream {
        let Self { events, pause, gate } = self;
        let left = VecDeque::from(events);
        Box::pin(stream::unfold((left, gate, false), move |(mut left, mut gate, started)| async move {
            let event = left.pop_front()?;
            if started {
                tokio::time::sleep(pause).await;
                if let Some(gate) = gate.take() {
                    let _ = gate.await;
                }
            }
            Some((Ok(event), (left, gate, true)))
        }))
    }
}

/// Without a script it answers a turn with "default-part1 default-part2" and lets a prefetch pass.
#[derive(Default)]
pub struct FakeModel {
    requests: Mutex<Vec<PreparedRequest>>,
    turns: Mutex<VecDeque<Result<Script, ProviderError>>>,
    prefetches: Mutex<VecDeque<Script>>,
    calls: AtomicU32,
}

impl FakeModel {
    pub fn usage_event() -> ModelEvent {
        ModelEvent::Usage { usage: TokenUsage { input_tokens: 12, output_tokens: 6, ..TokenUsage::default() } }
    }

    /// The next turn answers with this text, slowly enough to see the parts arrive.
    pub fn push_text(&self, chunks: &[&str]) {
        self.turns.lock().unwrap().push_back(Ok(Script::answer(chunks)));
    }

    /// The next turn says the first part. The rest waits until something is sent, or the sender is gone.
    pub fn push_held(&self, first: &str, rest: &str) -> oneshot::Sender<()> {
        let (go_on, gate) = oneshot::channel();
        self.turns.lock().unwrap().push_back(Ok(Script { gate: Some(gate), ..Script::answer(&[first, rest]) }));
        go_on
    }

    /// The provider refuses the next request, and would refuse it again.
    pub fn push_refusal(&self) {
        let error = ProviderError::Transport { message: "HTTP 400: refused by the test".to_owned(), retryable: false };
        self.turns.lock().unwrap().push_back(Err(error));
    }

    /// The next step only calls this tool.
    pub fn push_call(&self, tool: &str, input: Value) {
        let call = self.call(tool, input);
        self.push_events(vec![call, Self::calls_end()], Duration::from_millis(5));
    }

    /// A call with an id of its own.
    pub fn call(&self, tool: &str, input: Value) -> ModelEvent {
        let id = format!("call-{}", self.calls.fetch_add(1, Ordering::Relaxed));
        ModelEvent::ToolCall { call_id: CallId::new(id), name: tool.to_owned(), input }
    }

    /// The end of a step that waits for its tools.
    pub fn calls_end() -> ModelEvent {
        ModelEvent::Finished { finish_reason: "tool_calls".to_owned(), native_finish_reason: None }
    }

    pub fn push_events(&self, events: Vec<ModelEvent>, pause: Duration) {
        self.turns.lock().unwrap().push_back(Ok(Script { events, pause, gate: None }));
    }

    /// The requests since the last call.
    pub fn take_requests(&self) -> Vec<PreparedRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

impl RequestProvider for FakeModel {
    fn capabilities(&self) -> RequestCapabilities {
        RequestCapabilities {
            rewind_available: true,
            squash_strategy: SquashStrategy::NativeArrayRewind,
            ..RequestCapabilities::default()
        }
    }

    fn prepare(&self, request: PreparedRequest) -> Result<WireRequest, ProviderError> {
        self.requests.lock().unwrap().push(request.clone());
        let mut payload =
            serde_json::to_value(&request).map_err(|e| ProviderError::Protocol { message: e.to_string() })?;
        payload["tools"] = request.tools_schema["tools"].clone();
        Ok(WireRequest {
            request_key: format!("{}:{}", request.run_id.as_str(), request.step_id.as_str()),
            provider_id: request.provider_id,
            model_id: request.model_id,
            wire_hash: "fake-wire-hash".to_owned(),
            payload,
            without_pictures: None,
        })
    }

    fn start(&self, request: WireRequest, _cancel: CancellationToken) -> BoxFuture<Result<ModelStream, ProviderError>> {
        let script = if request.request_key.starts_with("prefetch:") {
            let next = self.prefetches.lock().unwrap().pop_front();
            next.unwrap_or_else(|| Script::text(&[r#"{"action":"pass"}"#], Duration::from_millis(5)))
        } else {
            match self.turns.lock().unwrap().pop_front() {
                Some(Ok(script)) => script,
                Some(Err(error)) => return Box::pin(std::future::ready(Err(error))),
                None => Script::text(&["default-part1 ", "default-part2"], Duration::from_millis(40)),
            }
        };
        // A script may only call what the request offers.
        let offered = request.payload["tools"].as_array();
        for event in &script.events {
            let ModelEvent::ToolCall { name, .. } = event else { continue };
            let known = offered.expect("request tools").iter().any(|tool| tool["name"] == name.as_str());
            assert!(known, "the request does not offer the tool {name}");
        }
        Box::pin(std::future::ready(Ok(script.play())))
    }
}
