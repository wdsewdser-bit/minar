//! 仅用于测试的零网络假后端与假工具执行器（W05）。
//! Zero-network fake backend and fake tool runner for deterministic runtime contract tests (W05).

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_core::Stream;
use harness_types::{
    CallId, ModelEvent, PreparedRequest, ProviderError, RequestCapabilities, TokenUsage,
};
use serde_json::Value;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::actor::{BoxFuture, ModelStream, RuntimeBackend, ToolExecResult, ToolRunner};

/// 单步模型脚本：可编排事件列表、人工延迟或握手栅栏（零网络请求）。
/// Scripted model step for `FakeBackend`, supporting events, delays, and deterministic barriers.
#[derive(Clone, Debug)]
pub struct FakeStepScript {
    pub events: Vec<Result<ModelEvent, ProviderError>>,
    pub delay: Option<Duration>,
    /// 当该步进入 `run_step` 时触发通知（用于并发与取消竞态测试）/ Notified when step begins.
    pub on_start: Option<Arc<Notify>>,
    /// 若设置，则在发射 `events` 前等待此通知或取消信号 / Wait for release before emitting events.
    pub wait_for_release: Option<Arc<Notify>>,
}

impl FakeStepScript {
    /// 仅返回纯文本并正常结束 / Emit a single text delta and finish.
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            events: vec![
                Ok(ModelEvent::TextDelta {
                    text: content.into(),
                }),
                Ok(ModelEvent::Finished {
                    finish_reason: "stop".to_string(),
                    native_finish_reason: None,
                }),
            ],
            delay: None,
            on_start: None,
            wait_for_release: None,
        }
    }

    /// 返回纯文本与指定 `cache_read_tokens` 用量统计 / Emit text delta, usage with cache_read_tokens, and finish.
    pub fn text_with_cache_read(content: impl Into<String>, cache_read_tokens: u64) -> Self {
        Self {
            events: vec![
                Ok(ModelEvent::TextDelta {
                    text: content.into(),
                }),
                Ok(ModelEvent::Usage {
                    usage: TokenUsage {
                        input_tokens: cache_read_tokens + 200,
                        output_tokens: 64,
                        cache_read_tokens,
                        cache_write_tokens: 0,
                        reasoning_tokens: None,
                        ..TokenUsage::default()
                    },
                }),
                Ok(ModelEvent::Finished {
                    finish_reason: "stop".to_string(),
                    native_finish_reason: None,
                }),
            ],
            delay: None,
            on_start: None,
            wait_for_release: None,
        }
    }

    /// 返回空回合（无文本、无工具调用、直接结束）/ Emit an empty model turn.
    pub fn empty() -> Self {
        Self {
            events: vec![Ok(ModelEvent::Finished {
                finish_reason: "stop".to_string(),
                native_finish_reason: None,
            })],
            delay: None,
            on_start: None,
            wait_for_release: None,
        }
    }

    /// 发射工具调用并结束本步 / Emit one or more tool calls and finish this step.
    pub fn tool_calls(calls: Vec<(CallId, String, Value)>) -> Self {
        let mut events: Vec<Result<ModelEvent, ProviderError>> = calls
            .into_iter()
            .map(|(call_id, name, input)| {
                Ok(ModelEvent::ToolCall {
                    call_id,
                    name,
                    input,
                })
            })
            .collect();
        events.push(Ok(ModelEvent::Finished {
            finish_reason: "tool_calls".to_string(),
            native_finish_reason: None,
        }));
        Self {
            events,
            delay: None,
            on_start: None,
            wait_for_release: None,
        }
    }

    /// 模拟流中返回供应商错误 / Fail the step with a `ProviderError`.
    pub fn error(err: ProviderError) -> Self {
        Self {
            events: vec![Err(err)],
            delay: None,
            on_start: None,
            wait_for_release: None,
        }
    }

    /// 附加确定性栅栏（用于测试运行中取消与并发串行化）/ Attach start/release barriers.
    pub fn with_barriers(
        mut self,
        on_start: Arc<Notify>,
        wait_for_release: Arc<Notify>,
    ) -> Self {
        self.on_start = Some(on_start);
        self.wait_for_release = Some(wait_for_release);
        self
    }

    /// 附加耗时延迟 / Attach an artificial delay before emitting events.
    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = Some(delay);
        self
    }

    /// 使用自定义事件序列构建脚本（如流式多条 Usage）/ Construct a script with custom events.
    pub fn from_events(events: Vec<Result<ModelEvent, ProviderError>>) -> Self {
        Self {
            events,
            delay: None,
            on_start: None,
            wait_for_release: None,
        }
    }
}

/// 零网络内存假后端，记录收到的每一份 `PreparedRequest` 以供断言。
/// In-memory zero-network fake backend recording every `PreparedRequest`.
#[derive(Clone, Debug)]
pub struct FakeBackend {
    capabilities: RequestCapabilities,
    scripts: Arc<Mutex<VecDeque<FakeStepScript>>>,
    recorded_requests: Arc<Mutex<Vec<PreparedRequest>>>,
    input_boundary: crate::InputBoundary,
    input_controls: Arc<Mutex<Vec<Arc<crate::TurnInputControl>>>>,
    safety_window_arms: Arc<Mutex<u32>>,
}

impl Default for FakeBackend {
    fn default() -> Self {
        Self::new(RequestCapabilities::native_api(300))
    }
}

impl FakeBackend {
    /// 使用给定能力预设构造假后端 / Create a fake backend with specified capabilities.
    pub fn new(capabilities: RequestCapabilities) -> Self {
        Self {
            capabilities,
            scripts: Arc::new(Mutex::new(VecDeque::new())),
            recorded_requests: Arc::new(Mutex::new(Vec::new())),
            input_boundary: crate::InputBoundary::Api,
            input_controls: Arc::new(Mutex::new(Vec::new())),
            safety_window_arms: Arc::new(Mutex::new(0)),
        }
    }

    /// 安全拦截后被要求切换新窗口的次数 / How many times a safety-block window switch was armed.
    pub fn safety_window_arms(&self) -> u32 {
        *self.safety_window_arms.lock().expect("arms lock")
    }

    /// 指定回合中途输入的边界类型（默认由 actor 持有工具循环）/ Choose who owns the tool loop.
    pub fn with_input_boundary(mut self, boundary: crate::InputBoundary) -> Self {
        self.input_boundary = boundary;
        self
    }

    /// 每个模型步收到的输入控制句柄，按请求顺序 / The input control handed to each step, in request order.
    pub fn input_controls(&self) -> Vec<Arc<crate::TurnInputControl>> {
        self.input_controls.lock().expect("controls lock").clone()
    }

    /// 入队一个模型步骤脚本 / Push a scripted step onto the FIFO queue.
    pub fn push_script(&self, script: FakeStepScript) {
        self.scripts.lock().expect("scripts lock").push_back(script);
    }

    /// 批量入队步骤脚本 / Push multiple scripted steps in order.
    pub fn push_scripts(&self, scripts: impl IntoIterator<Item = FakeStepScript>) {
        let mut guard = self.scripts.lock().expect("scripts lock");
        guard.extend(scripts);
    }

    /// 返回迄今收到的所有 `PreparedRequest` 快照 / Return all captured `PreparedRequest`s.
    pub fn recorded_requests(&self) -> Vec<PreparedRequest> {
        self.recorded_requests.lock().expect("requests lock").clone()
    }
}

impl RuntimeBackend for FakeBackend {
    fn capabilities(&self) -> RequestCapabilities {
        self.capabilities.clone()
    }

    fn arm_safety_window_switch(&self, _session: &harness_types::SessionId) -> bool {
        *self.safety_window_arms.lock().expect("arms lock") += 1;
        true
    }

    fn input_boundary(&self, _session: &harness_types::SessionId, _provider: &harness_types::ProviderId, _run: &harness_types::RunId) -> crate::InputBoundary {
        self.input_boundary
    }

    fn run_step_with_dispatch(&self, request: PreparedRequest, cancel: CancellationToken, dispatch: Option<Arc<crate::StepDispatch>>, input_control: Arc<crate::TurnInputControl>, _stable_prefix: Option<harness_types::backend::StableDeveloperPrefix>) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.input_controls.lock().expect("controls lock").push(input_control);
        if let Some(dispatch) = dispatch {
            if let Err(error) = dispatch.begin() { return Box::pin(async { Err(error) }); }
        }
        self.run_step(request, cancel)
    }

    fn run_step(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.recorded_requests
            .lock()
            .expect("requests lock")
            .push(request);
        let script = self
            .scripts
            .lock()
            .expect("scripts lock")
            .pop_front()
            .unwrap_or_else(FakeStepScript::empty);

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
            if let Some(delay) = script.delay {
                tokio::select! {
                    _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                    _ = tokio::time::sleep(delay) => {}
                }
            }
            if cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            let stream = VecStream {
                items: VecDeque::from(script.events),
            };
            Ok(Box::pin(stream) as ModelStream)
        })
    }
}

struct VecStream {
    items: VecDeque<Result<ModelEvent, ProviderError>>,
}

impl Stream for VecStream {
    type Item = Result<ModelEvent, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(self.items.pop_front())
    }
}

/// 内存假工具执行器：按脚本 FIFO 返回工具结果，或按工具名给出合理默认只读结果。
/// In-memory fake tool runner returning scripted results or deterministic defaults.
#[derive(Clone, Debug)]
enum FakeToolAction {
    Return(ToolExecResult),
    Panic(String),
}

#[derive(Clone, Debug, Default)]
pub struct FakeToolRunner {
    scripted: Arc<Mutex<VecDeque<FakeToolAction>>>,
    executed_calls: Arc<Mutex<Vec<(CallId, String, Value)>>>,
}


impl FakeToolRunner {
    pub fn new() -> Self {
        Self::default()
    }

    /// 入队一个工具执行结果 / Push a scripted `ToolExecResult`.
    pub fn push_result(&self, result: ToolExecResult) {
        self.scripted
            .lock()
            .expect("scripted lock")
            .push_back(FakeToolAction::Return(result));
    }

    /// 批量入队工具执行结果 / Push multiple scripted `ToolExecResult`s.
    pub fn push_results(&self, results: impl IntoIterator<Item = ToolExecResult>) {
        self.scripted
            .lock()
            .expect("scripted lock")
            .extend(results.into_iter().map(FakeToolAction::Return));
    }

    /// 入队一次模拟工具执行 panic（用于边界恢复测试）/ Push a simulated tool panic.
    pub fn push_panic(&self, message: impl Into<String>) {
        self.scripted
            .lock()
            .expect("scripted lock")
            .push_back(FakeToolAction::Panic(message.into()));
    }

    /// 返回实际执行过的工具调用记录 / Return recorded tool invocations.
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
        self.executed_calls
            .lock()
            .expect("calls lock")
            .push((call_id, name.clone(), input));
        let scripted = self.scripted.lock().expect("scripted lock").pop_front();
        Box::pin(async move {
            if cancel.is_cancelled() {
                return ToolExecResult {
                    images: Vec::new(),
                    output: "cancelled".to_string(),
                    is_error: true,
                    applied_file_changes: 0,
                    tracked_op_succeeded: false,
                    squash_requested: false,
                    preflight_status: None,
                    slump_signal: None,
                    slump_outcomes: Vec::new(),
                    harness_notes: Vec::new(), hot_files: Vec::new(),
                };
            }
            match scripted {
                Some(FakeToolAction::Return(res)) => res,
                Some(FakeToolAction::Panic(msg)) => panic!("{msg}"),
                None => ToolExecResult::ok_readonly(format!("ok:{name}")),
            }
        })
    }
}
