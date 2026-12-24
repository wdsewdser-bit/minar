//! 单实例额度探针与缓存 / Single-flight quota probe and cache.
use crate::{
    agy_bridge::{parse_agy_usage_json, AgyCommandRunner, AgyQuotaSnapshot},
    BoxFuture,
};
use harness_types::ProviderError;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::watch, time::Instant};
use tokio_util::sync::CancellationToken;

type ProbeResult = Result<AgyQuotaSnapshot, ProviderError>;
/// 主动查询可接受的样本年龄，也是失败后的重试间隔 / How old a sample may be for an explicit query; also the wait after a failed probe.
const RECENT: Duration = Duration::from_secs(30);

#[derive(Default)]
struct State {
    result: Option<ProbeResult>,
    last_good: Option<AgyQuotaSnapshot>,
    observed_at_ms: Option<i64>,
    attempted: Option<Instant>,
    active: Option<watch::Receiver<Option<ProbeResult>>>,
    stopped: bool,
}

/// 缓存状态由 RPC 立即读取，失败也有冷却时间 / RPC reads immediately; failures also have a cooldown.
pub struct UsageSnapshot {
    pub snapshot: Option<AgyQuotaSnapshot>,
    pub stale: bool,
    pub refreshing: bool,
    pub observed_at_ms: Option<i64>,
    pub error: Option<String>,
}

pub(crate) struct UsageProbe {
    state: Mutex<State>,
    cancel: CancellationToken,
    timeout: Duration,
    ttl: Duration,
    bin: PathBuf,
    runner: Arc<dyn AgyCommandRunner>,
    /// 单个账号的登录目录；`None` 为本机默认登录 / Login directory of one account; `None` is the default login of the machine.
    account_dir: Option<PathBuf>,
}
impl UsageProbe {
    pub(crate) fn new(bin: PathBuf, runner: Arc<dyn AgyCommandRunner>, timeout: Duration, ttl: Duration) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            cancel: CancellationToken::new(),
            timeout,
            ttl,
            bin,
            runner,
            account_dir: None,
        })
    }
    /// 同一探针换成某个账号的登录，本探针关停时一并停止 / The same probe for the login of one account; shutting this one down stops it too.
    pub(crate) fn for_account(&self, account_dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            cancel: self.cancel.child_token(),
            timeout: self.timeout,
            ttl: self.ttl,
            bin: self.bin.clone(),
            runner: Arc::clone(&self.runner),
            account_dir: Some(account_dir.to_owned()),
        })
    }
    fn request(self: &Arc<Self>, max_age: Duration) -> watch::Receiver<Option<ProbeResult>> {
        self.request_locked(&mut self.state.lock().expect("usage_state"), max_age)
    }
    fn request_locked(self: &Arc<Self>, state: &mut State, max_age: Duration) -> watch::Receiver<Option<ProbeResult>> {
        if let Some(rx) = &state.active {
            return rx.clone();
        }
        if state.stopped || self.cancel.is_cancelled() {
            return watch::channel(Some(Err(ProviderError::Cancelled))).1;
        }
        // 没登录不会自己变，等缓存到期再查 / Being signed out does not change by itself: wait for the cache to expire.
        let failed = matches!(&state.result, Some(Err(e)) if !matches!(e, ProviderError::AuthRequired { .. }));
        let max_age = if failed { max_age.min(RECENT) } else { max_age };
        if state.attempted.is_some_and(|t| t.elapsed() < max_age) {
            return watch::channel(state.result.clone()).1;
        }
        let (tx, rx) = watch::channel(None);
        state.active = Some(rx.clone());
        let this = Arc::clone(self);
        // 子进程的截止时间和取消由阻塞工作者执行，不靠丢弃 future / Worker enforces cancellation and deadline, not a dropped future.
        tokio::task::spawn_blocking(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                this.runner
                    .usage_for_account(&this.bin, this.account_dir.as_deref(), &this.cancel, this.timeout)
                    .and_then(|raw| parse_agy_usage_json(&raw))
            }))
            .unwrap_or_else(|_| {
                Err(ProviderError::Transport { message: "usage worker panicked".into(), retryable: true })
            });
            let mut state = this.state.lock().expect("usage_state");
            if let Ok(snapshot) = &result {
                state.last_good = Some(snapshot.clone());
                state.observed_at_ms = Some(
                    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis()
                        as i64,
                );
            }
            state.result = Some(result.clone());
            state.attempted = Some(Instant::now());
            state.active = None;
            let _ = tx.send(Some(result));
        });
        rx
    }
    pub(crate) fn query(self: &Arc<Self>) -> BoxFuture<ProbeResult> {
        let this = Arc::clone(self);
        Box::pin(async move {
            let mut rx = this.request(this.ttl.min(RECENT));
            loop {
                if let Some(result) = rx.borrow().clone() {
                    return result;
                }
                if rx.changed().await.is_err() {
                    return Err(ProviderError::Cancelled);
                }
            }
        })
    }
    pub(crate) fn snapshot(self: &Arc<Self>) -> UsageSnapshot {
        self.snapshot_within(self.ttl)
    }
    /// 不看缓存年龄，立即重新探测；已有探针在跑则沿用 / Probe again whatever the age of the cache, or join the probe already running.
    pub(crate) fn refresh(self: &Arc<Self>) -> UsageSnapshot {
        self.snapshot_within(Duration::ZERO)
    }
    fn snapshot_within(self: &Arc<Self>, max_age: Duration) -> UsageSnapshot {
        // One lock for both: a quick probe could end in between, and the refresh would look as if it had not begun.
        let mut state = self.state.lock().expect("usage_state");
        let _ = self.request_locked(&mut state, max_age);
        UsageSnapshot {
            snapshot: state.last_good.clone(),
            observed_at_ms: state.observed_at_ms,
            error: state.result.as_ref().and_then(|r| r.as_ref().err()).map(|e| e.to_string()),
            stale: state.result.as_ref().is_none_or(|r| r.is_err())
                || state.attempted.is_none_or(|t| t.elapsed() >= self.ttl),
            refreshing: state.active.is_some(),
        }
    }
    pub(crate) async fn shutdown(&self) {
        let active = {
            let mut state = self.state.lock().expect("usage_state");
            state.stopped = true;
            self.cancel.cancel();
            state.active.clone()
        };
        if let Some(mut rx) = active {
            while rx.borrow().is_none() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        }
    }
}
