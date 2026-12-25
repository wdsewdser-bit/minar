//! A backend and a tool runner that play a script and record what they are asked.
//!
//! Only for tests: other crates get this module with the feature `test-support`, the integration tests of this
//! crate compile the file as a module of their own.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use futures_core::Stream;
use harness_types::{CallId, ChannelKind, ModelEvent, PreparedRequest, ProviderError, RequestCapabilities, TokenUsage};
use serde_json::Value;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::actor::{BoxFuture, ModelStream, RuntimeBackend, ToolExecResult, ToolRunner};

/// One model step: what it sends, and when.
#[derive(Clone, Debug)]
pub struct FakeStepScript {
    pub events: Vec<Result<ModelEvent, ProviderError>>,
    /// Notified when the step starts.
    pub on_start: Option<Arc<Notify>>,
    /// Holds the events back until the test lets go of them.
    pub wait_for_release: Option<Arc<Notify>>,
    /// Holds the last event back until the test lets go of it.
    pub open_until: Option<Arc<Notify>>,
}

fn finished(reason: &str) -> Result<ModelEvent, ProviderError> {
    Ok(ModelEvent::Finished { finish_reason: reason.to_string(), native_finish_reason: None })
}

impl FakeStepScript {
    pub fn from_events(events: Vec<Result<ModelEvent, ProviderError>>) -> Self {
        Self { events, on_start: None, wait_for_release: None, open_until: None }
    }

    pub fn text(content: impl Into<String>) -> Self {
        Self::from_events(vec![Ok(ModelEvent::TextDelta { text: content.into() }), finished("stop")])
    }

    /// A text whose usage tells how much of the prompt came from the cache.
    pub fn text_with_cache_read(content: impl Into<String>, cache_read_tokens: u64) -> Self {
        let input_tokens = cache_read_tokens + 200;
        let usage = TokenUsage { input_tokens, output_tokens: 64, cache_read_tokens, ..TokenUsage::default() };
        Self::from_events(vec![
            Ok(ModelEvent::TextDelta { text: content.into() }),
            Ok(ModelEvent::Usage { usage }),
            finished("stop"),
        ])
    }

    /// A step without a text or a tool call.
    pub fn empty() -> Self {
        Self::from_events(vec![finished("stop")])
    }

    pub fn tool_calls(calls: Vec<(CallId, String, Value)>) -> Self {
        let calls = calls.into_iter().map(|(call_id, name, input)| Ok(ModelEvent::ToolCall { call_id, name, input }));
        Self::from_events(calls.chain([finished("tool_calls")]).collect())
    }

    pub fn error(err: ProviderError) -> Self {
        Self::from_events(vec![Err(err)])
    }

    /// Lets the test see the start of the step and choose when it goes on.
    pub fn with_barriers(mut self, on_start: Arc<Notify>, wait_for_release: Arc<Notify>) -> Self {
        self.on_start = Some(on_start);
        self.wait_for_release = Some(wait_for_release);
        self
    }

    /// The model has taken the request, and the step goes on until the test lets go of it.
    pub fn open_until(mut self, release: Arc<Notify>) -> Self {
        self.open_until = Some(release);
        self
    }
}

/// Plays its scripts in order; without a script a step is empty. Keeps every request it gets.
#[derive(Clone, Debug)]
pub struct FakeBackend {
    capabilities: RequestCapabilities,
    scripts: Arc<Mutex<VecDeque<FakeStepScript>>>,
    recorded_requests: Arc<Mutex<Vec<PreparedRequest>>>,
    channel: ChannelKind,
    input_controls: Arc<Mutex<Vec<Arc<crate::TurnInputControl>>>>,
    safety_window_arms: Arc<Mutex<u32>>,
}

impl Default for FakeBackend {
    fn default() -> Self {
        Self::new(RequestCapabilities::native_api(300))
    }
}

impl FakeBackend {
    pub fn new(capabilities: RequestCapabilities) -> Self {
        Self {
            capabilities,
            scripts: Arc::new(Mutex::new(VecDeque::new())),
            recorded_requests: Arc::new(Mutex::new(Vec::new())),
            channel: ChannelKind::Chat,
            input_controls: Arc::new(Mutex::new(Vec::new())),
            safety_window_arms: Arc::new(Mutex::new(0)),
        }
    }

    /// How often the actor asked for a new window because the provider refused a turn.
    pub fn safety_window_arms(&self) -> u32 {
        *self.safety_window_arms.lock().expect("arms lock")
    }

    /// Chooses who calls the tools, and so where a message sent during a turn can enter. Default: the actor.
    pub fn with_channel(mut self, channel: ChannelKind) -> Self {
        self.channel = channel;
        self
    }

    /// The input control of every step, in the order of the requests.
    pub fn input_controls(&self) -> Vec<Arc<crate::TurnInputControl>> {
        self.input_controls.lock().expect("controls lock").clone()
    }

    pub fn push_script(&self, script: FakeStepScript) {
        self.scripts.lock().expect("scripts lock").push_back(script);
    }

    pub fn push_scripts(&self, scripts: impl IntoIterator<Item = FakeStepScript>) {
        let mut guard = self.scripts.lock().expect("scripts lock");
        guard.extend(scripts);
    }

    pub fn recorded_requests(&self) -> Vec<PreparedRequest> {
        self.recorded_requests.lock().expect("requests lock").clone()
    }
}

impl RuntimeBackend for FakeBackend {
    fn capabilities(&self) -> RequestCapabilities {
        self.capabilities.clone()
    }

    fn arm_safety_window_switch(&self, _session: &harness_types::SessionId) {
        *self.safety_window_arms.lock().expect("arms lock") += 1;
    }

    fn channel(&self, _: &harness_types::SessionId, _: &harness_types::ProviderId) -> Option<ChannelKind> {
        Some(self.channel)
    }

    fn run_step_with_dispatch(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
        dispatch: Option<Arc<crate::StepDispatch>>,
        input_control: Arc<crate::TurnInputControl>,
        _stable_prefix: Option<harness_types::backend::StableDeveloperPrefix>,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.input_controls.lock().expect("controls lock").push(input_control);
        if let Some(dispatch) = dispatch {
            if let Err(error) = dispatch.begin() {
                return Box::pin(async { Err(error) });
            }
        }
        self.run_step(request, cancel)
    }

    fn run_step(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.recorded_requests.lock().expect("requests lock").push(request);
        let script = self.scripts.lock().expect("scripts lock").pop_front().unwrap_or_else(FakeStepScript::empty);

        Box::pin(async move {
            if let Some(notify) = script.on_start {
                notify.notify_waiters();
            }
            if let Some(release) = script.wait_for_release {
                tokio::select! {
                    _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                    _ = release.notified() => {}
                }
            }
            if cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            let release =
                script.open_until.map(|release| Box::pin(async move { release.notified().await }) as BoxFuture<()>);
            let stream = VecStream { items: VecDeque::from(script.events), release };
            Ok(Box::pin(stream) as ModelStream)
        })
    }
}

struct VecStream {
    items: VecDeque<Result<ModelEvent, ProviderError>>,
    release: Option<BoxFuture<()>>,
}

impl Stream for VecStream {
    type Item = Result<ModelEvent, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let last = self.items.len() == 1;
        if let Some(release) = self.release.as_mut().filter(|_| last) {
            std::task::ready!(release.as_mut().poll(cx));
            self.release = None;
        }
        Poll::Ready(self.items.pop_front())
    }
}

#[derive(Clone, Debug)]
enum FakeToolAction {
    Return(ToolExecResult),
    Panic(String),
}

/// Returns its results in order; without one a call is read-only and answers `ok:<name>`. Keeps every call.
#[derive(Clone, Debug, Default)]
pub struct FakeToolRunner {
    scripted: Arc<Mutex<VecDeque<FakeToolAction>>>,
    executed_calls: Arc<Mutex<Vec<(CallId, String, Value)>>>,
}

impl FakeToolRunner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_result(&self, result: ToolExecResult) {
        self.scripted.lock().expect("scripted lock").push_back(FakeToolAction::Return(result));
    }

    pub fn push_results(&self, results: impl IntoIterator<Item = ToolExecResult>) {
        self.scripted.lock().expect("scripted lock").extend(results.into_iter().map(FakeToolAction::Return));
    }

    /// The next call panics.
    pub fn push_panic(&self, message: impl Into<String>) {
        self.scripted.lock().expect("scripted lock").push_back(FakeToolAction::Panic(message.into()));
    }

    pub fn executed_calls(&self) -> Vec<(CallId, String, Value)> {
        self.executed_calls.lock().expect("calls lock").clone()
    }
}

impl ToolRunner for FakeToolRunner {
    fn execute(
        &self,
        call_id: CallId,
        name: String,
        input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        self.executed_calls.lock().expect("calls lock").push((call_id, name.clone(), input));
        let scripted = self.scripted.lock().expect("scripted lock").pop_front();
        Box::pin(async move {
            if cancel.is_cancelled() {
                return ToolExecResult::failed("cancelled");
            }
            match scripted {
                Some(FakeToolAction::Return(res)) => res,
                Some(FakeToolAction::Panic(msg)) => panic!("{msg}"),
                None => ToolExecResult::ok_readonly(format!("ok:{name}")),
            }
        })
    }
}
