//! Shared lazy browser service. Sync callers only wait on a bounded channel, never a gateway lock.
mod cdp;
mod handoff;
mod page;
mod policy;
mod process;
pub use handoff::BrowserHandoff;
use harness_process::keeper::KeeperProcesses;

use crate::{CancelToken, ToolsError};
use cdp::Cdp;
use harness_store::Store;
use policy::{domain, requested_domains, valid_url};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex, OnceLock, Weak,
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc as channel;

type Result<T> = std::result::Result<T, String>;
static SESSION_SEQ: AtomicU64 = AtomicU64::new(1);
static REFERENCE_SEQ: AtomicU64 = AtomicU64::new(1);
static GLOBAL: OnceLock<BrowserService> = OnceLock::new();

/// The longest that a call may take, with the time in the queue, and the parts of it. show_window starts the browser
/// again. The start is no step: on a busy machine it takes longer than any of them.
#[derive(Clone, Copy)]
struct Limits {
    call: Duration,
    start: Duration,
    step: Duration,
    window: Duration,
}
const LIMITS: Limits = Limits {
    call: Duration::from_secs(24),
    start: Duration::from_secs(20),
    step: Duration::from_secs(8),
    window: Duration::from_secs(12),
};
impl Limits {
    /// For one answer of the browser: less than a step, so that the error names the call that got none.
    fn answer(&self) -> Duration {
        self.step - Duration::from_secs(1)
    }
}

/// Each instance owns its profile: HARNESS_BROWSER_PROFILE, else `<HARNESS_HOME or ~/.harness>/browser-profile`.
pub fn default_profile() -> Option<PathBuf> {
    profile_from(|key| std::env::var_os(key))
}
fn profile_from(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    match var("HARNESS_BROWSER_PROFILE").filter(|profile| !profile.is_empty()) {
        Some(profile) => Some(profile.into()),
        None => Some(harness_process::harness_home_in(var)?.join("browser-profile")),
    }
}

#[derive(Clone)]
pub struct BrowserService {
    tx: channel::UnboundedSender<BrowserMessage>,
    local_process_active: Arc<AtomicBool>,
    // Named sessions are needed only by the opt-in keeper service.
    owners: Arc<Mutex<HashMap<String, NamedOwner>>>,
    limits: Limits,
}
type Domains = Arc<Mutex<HashSet<String>>>;
struct NamedOwner {
    id: u64,
    lease: Weak<Lease>,
    approved: Domains,
}
enum BrowserMessage {
    Call(Request),
    Detach(mpsc::Sender<Result<BrowserHandoff>>),
    Restore(BrowserHandoff, mpsc::Sender<Result<()>>),
}
enum Reply {
    Progress(Value),
    Done(Value),
    Cancelled,
    Wake,
}
pub struct BrowserCall {
    pub value: Value,
    pub images: Vec<harness_types::ToolImage>,
}
struct Request {
    images: Arc<Mutex<Vec<harness_types::ToolImage>>>,
    session: u64,
    steps: Vec<Value>,
    allowed: HashSet<String>,
    store: Option<Store>,
    deadline: Instant,
    cancel: CancelToken,
    started: Arc<AtomicBool>,
    reply: mpsc::Sender<Reply>,
    close: bool,
    root: Option<PathBuf>,
}
struct Lease {
    service: BrowserService,
    id: u64,
    name: Option<String>,
}
impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(name) = &self.name {
            let mut owners = self.service.owners.lock().unwrap();
            if owners.get(name).is_some_and(|e| e.id == self.id && e.lease.strong_count() == 0) {
                owners.remove(name);
            }
        }
        let (reply, _) = mpsc::channel();
        let _ = self.service.tx.send(BrowserMessage::Call(Request {
            images: Arc::new(Mutex::new(Vec::new())),
            session: self.id,
            steps: vec![],
            allowed: HashSet::new(),
            store: None,
            deadline: Instant::now() + LIMITS.call,
            cancel: CancelToken::new(),
            started: Arc::new(AtomicBool::new(false)),
            reply,
            close: true,
            root: None,
        }));
    }
}
#[derive(Clone)]
pub struct BrowserSession {
    lease: Arc<Lease>,
    enabled: bool,
    approved: Arc<Mutex<HashSet<String>>>,
    root: Option<PathBuf>,
}
impl BrowserService {
    /// For isolated tests; production uses global(). The limits only catch a hang: a machine that runs many tests at
    /// once starts a browser slowly, and the calls of many sessions wait for it.
    pub fn new(profile: PathBuf, idle: Duration) -> Self {
        let hang = Duration::from_secs(120);
        Self::make(profile, idle, None, Limits { call: hang, start: hang, step: hang, window: hang })
    }
    pub fn new_with_keeper(profile: PathBuf, idle: Duration, keeper: Arc<dyn KeeperProcesses>) -> Self {
        Self::make(profile, idle, Some(keeper), LIMITS)
    }
    fn make(profile: PathBuf, idle: Duration, keeper: Option<Arc<dyn KeeperProcesses>>, limits: Limits) -> Self {
        let (tx, mut rx) = channel::unbounded_channel::<BrowserMessage>();
        let owners = Arc::new(Mutex::new(HashMap::<String, NamedOwner>::new()));
        let named_owners = owners.clone();
        let local_process_active = Arc::new(AtomicBool::new(false));
        let active = local_process_active.clone();
        std::thread::Builder::new().name("harness-browser".into()).spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("browser runtime");
            rt.block_on(async move {
                let mut browser: Option<Browser> = None;
                loop {
                    let request = if browser.is_some() {
                        match tokio::time::timeout(idle,rx.recv()).await {
                            Ok(r) => r,
                            Err(_) => { if let Some(mut b) = browser.take() { b.shutdown().await; } active.store(false, Ordering::Release); continue; }
                        }
                    } else { rx.recv().await };
                    let r = match request {
                        None => break,
                        Some(BrowserMessage::Call(r)) => r,
                        Some(BrowserMessage::Detach(reply)) => {
                            if keeper.is_none() { let _=reply.send(Err("browser is not keeper-owned".into())); continue; }
                            // This mailbox serializes batches (including show_window) and handoff.
                            // Dropping the CDP connection here must not close any page or Chromium.
                            let state = handoff::snapshot(browser.as_ref(), &named_owners);
                            drop(browser.take());
                            // Keep the mailbox alive for a pre-GO refusal on the same brain.
                            let _=reply.send(Ok(state)); continue;
                        }
                        Some(BrowserMessage::Restore(state, reply)) => {
                            let result = match (&keeper, &browser) {
                                (Some(k),None) => handoff::restore(&state, profile.clone(), k.clone()).await,
                                _ => Err("restore needs a fresh keeper browser service".into()),
                            };
                            let _ = reply.send(result.map(|restored| { browser=restored; }));
                            continue;
                        }
                    };
                    if r.close {
                        if r.session == 0 {
                            let mut status=json!({"cleanup_complete":true});
                            if let Some(mut b)=browser.take() {
                                let pid=b.process.pid();b.shutdown().await;
                                status=json!({"pid":pid,"cleanup_complete":b.process.terminate()});
                            }
                            // Reject further requests before acknowledging completed cleanup.
                            rx.close();
                            let _=r.reply.send(Reply::Done(status));break;
                        }
                        if let Some(b) = browser.as_mut() { b.close_session(r.session).await; }
                        continue;
                    }
                    if r.cancel.is_cancelled() {
                        let _ = r.reply.send(Reply::Cancelled);
                        continue;
                    }
                    if Instant::now() >= r.deadline { continue; }
                    r.started.store(true, Ordering::Release);
                    let cancel_notify = Arc::new(tokio::sync::Notify::new());
                    let notify_hook = cancel_notify.clone();
                    let _cancel_guard = r.cancel.on_cancel(move || notify_hook.notify_waiters());
                    if browser.as_mut().is_some_and(|b| b.process.exited()) { browser = None; }
                    let mut completed = Vec::new();
                    let mut error = None;
                    let mut cancelled_before_step = false;
                    if browser.is_none() {
                        active.store(keeper.is_none(), Ordering::Release);
                        let start_fut = tokio::time::timeout(
                            limits.start,
                            Browser::start(profile.clone(), false, keeper.clone(), limits),
                        );
                        let wait_cancel = async {
                            let notified = cancel_notify.notified();
                            tokio::pin!(notified);
                            notified.as_mut().enable();
                            if r.cancel.is_cancelled() { return; }
                            notified.await;
                        };
                        tokio::select! {
                            res = start_fut => match res {
                                Ok(Ok(b)) => browser = Some(b),
                                Ok(Err(e)) => error = Some(e),
                                Err(_) => error = Some(not_started(limits.start)),
                            },
                            _ = wait_cancel => {
                                cancelled_before_step = true;
                            }
                        }
                    }
                    active.store(keeper.is_none() && browser.is_some(), Ordering::Release);
                    if cancelled_before_step {
                        let _ = r.reply.send(Reply::Cancelled);
                        continue;
                    }
                    if let Some(b) = browser.as_mut() {
                        b.set_session_context(r.session, r.root.as_deref());
                        for (index,step) in r.steps.iter().enumerate() {
                            if r.cancel.is_cancelled() {
                                if completed.is_empty() {
                                    cancelled_before_step = true;
                                } else {
                                    error = Some("Cancelled; completed steps retained".into());
                                }
                                break;
                            }
                            let remaining = r.deadline.saturating_duration_since(Instant::now());
                            let cap = if step["action"]=="show_window" {limits.window} else {limits.step}.as_millis() as u64;
                            let ms = step["timeout_ms"].as_u64().unwrap_or(cap).clamp(1,cap);
                            let budget = remaining.min(Duration::from_millis(ms));
                            if budget.is_zero() { error=Some("Batch timeout; completed steps retained".into()); break; }
                            let action = b.step(r.session,step,&r.allowed,r.root.as_deref(),r.store.as_ref(),&r.images);
                            let cancelled = async {
                                let notified = cancel_notify.notified();
                                tokio::pin!(notified);
                                notified.as_mut().enable();
                                if r.cancel.is_cancelled() { return; }
                                notified.await;
                            };
                            let result = tokio::select! {result=tokio::time::timeout(budget,action)=>result.map_err(|_|"Step timeout"), _=cancelled=>Err("Cancelled")};
                            match result {
                                Ok(Ok(value)) => {
                                    if !value.is_null() { completed.push(json!({"step":index,"result":value})); }
                                    if r.reply.send(Reply::Progress(json!({"completed":completed}))).is_err() { break; }
                                }
                                Ok(Err(e)) => { error=Some(e); break; }
                                Err(reason) => {
                                    error=Some(format!("{reason}; completed steps retained; current step may have executed, do not replay automatically"));
                                    // Interrupt possibly non-terminating JS; invalidate all references.
                                    for p in b.pages.values_mut().filter(|p|p.owner==r.session) { p.refs.clear(); }
                                    if let Some(p)=b.active.get(&r.session).and_then(|id|b.pages.get(id)) {
                                        let _=tokio::time::timeout(Duration::from_millis(200),b.cdp.call(Some(&p.sid),"Runtime.terminateExecution",json!({}))).await;
                                    }
                                    break;
                                }
                            }
                        }
                        // Clear this session's file:// root immediately after batch settlement so it never leaks.
                        b.clear_session_root(r.session);
                        if cancelled_before_step {
                            let _ = r.reply.send(Reply::Cancelled);
                        } else {
                            let notices = b.notices(r.session);
                            let _ = r.reply.send(Reply::Done(json!({"completed":completed,"error":error,"notices":notices})));
                        }
                    } else { let _ = r.reply.send(Reply::Done(json!({"completed":completed,"error":error}))); }
                }
                if let Some(mut b) = browser { b.shutdown().await; }
                active.store(false, Ordering::Release);
            });
        }).expect("browser thread");
        Self { tx, owners, local_process_active, limits }
    }
    /// Ends the browser and waits until its processes are gone. Only tests call it, so the limit only catches a hang.
    pub fn shutdown(&self) -> Value {
        let (reply, rx) = mpsc::channel();
        if self
            .tx
            .send(BrowserMessage::Call(Request {
                images: Arc::new(Mutex::new(Vec::new())),
                session: 0,
                steps: vec![],
                allowed: HashSet::new(),
                store: None,
                deadline: Instant::now() + LIMITS.call,
                cancel: CancelToken::new(),
                started: Arc::new(AtomicBool::new(false)),
                reply,
                close: true,
                root: None,
            }))
            .is_err()
        {
            return json!({"cleanup_complete":true});
        }
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(Reply::Done(v)) => v,
            _ => json!({"cleanup_complete":false}),
        }
    }
    pub fn global() -> Self {
        GLOBAL
            .get_or_init(|| {
                Self::make(default_profile().expect("home directory"), Duration::from_secs(300), None, LIMITS)
            })
            .clone()
    }
    /// Stable logical owner used for restored gateways; CDP session ids are ephemeral.
    pub fn session_for(&self, name: &str, enabled: bool) -> BrowserSession {
        let mut owners = self.owners.lock().unwrap();
        let owner = owners.entry(name.to_owned()).or_insert_with(|| NamedOwner {
            id: SESSION_SEQ.fetch_add(1, Ordering::Relaxed),
            lease: Weak::new(),
            approved: Default::default(),
        });
        let lease = owner.lease.upgrade().unwrap_or_else(|| {
            let lease = Arc::new(Lease { service: self.clone(), id: owner.id, name: Some(name.into()) });
            owner.lease = Arc::downgrade(&lease);
            lease
        });
        BrowserSession { lease, enabled, approved: owner.approved.clone(), root: None }
    }
    /// Call after closing browser tool admission. Queued work settles before the snapshot.
    pub fn detach_for_hot(&self) -> Result<BrowserHandoff> {
        let (reply, rx) = mpsc::channel();
        self.tx.send(BrowserMessage::Detach(reply)).map_err(|_| "browser service stopped")?;
        rx.recv().map_err(|_| "browser service stopped")?
    }
    /// In-memory only. Call before constructing staged actors; no keeper/CDP I/O before GO.
    pub fn prepare_hot(&self, state: &BrowserHandoff) -> Result<()> {
        state.restore_owners(&self.owners)
    }
    /// Called after GO. If no actors were staged yet, this also binds their logical owners.
    pub fn restore_hot(&self, state: BrowserHandoff) -> Result<()> {
        self.prepare_hot(&state)?;
        let (reply, rx) = mpsc::channel();
        self.tx.send(BrowserMessage::Restore(state, reply)).map_err(|_| "browser service stopped")?;
        rx.recv().map_err(|_| "browser service stopped")?
    }
    pub fn session(&self, enabled: bool) -> BrowserSession {
        BrowserSession {
            lease: Arc::new(Lease {
                service: self.clone(),
                id: SESSION_SEQ.fetch_add(1, Ordering::Relaxed),
                name: None,
            }),
            enabled,
            approved: Default::default(),
            root: None,
        }
    }
}
impl BrowserSession {
    pub fn local_process_active(&self) -> bool {
        self.lease.service.local_process_active.load(Ordering::Acquire)
    }
    /// Workspace root for file: URLs; None means file URLs are refused.
    pub fn with_root(mut self, root: Option<PathBuf>) -> Self {
        self.root = root.and_then(|r| std::fs::canonicalize(r).ok());
        self
    }
    pub fn enabled(&self) -> bool {
        self.enabled
    }
    pub fn unapproved(&self, args: &Value) -> Result<Vec<String>> {
        let approved = self.approved.lock().unwrap();
        Ok(requested_domains(args, self.root.as_deref())?.into_iter().filter(|d| !approved.contains(d)).collect())
    }
    pub fn approve(&self, domains: &[String]) {
        self.approved.lock().unwrap().extend(domains.iter().cloned());
    }
    /// Caller must perform permission approval before calling; defaults do not auto-authorize domains.
    pub fn call(
        &self,
        args: Value,
        store: Option<Store>,
        cancel: Option<CancelToken>,
    ) -> std::result::Result<Value, ToolsError> {
        Ok(self.call_with_images(args, store, cancel)?.value)
    }
    pub fn call_with_images(
        &self,
        args: Value,
        store: Option<Store>,
        cancel: Option<CancelToken>,
    ) -> std::result::Result<BrowserCall, ToolsError> {
        let images = Arc::new(Mutex::new(Vec::new()));
        let value = self.call_inner(args, store, cancel, images.clone())?;
        let images = images.lock().unwrap().clone();
        Ok(BrowserCall { value, images })
    }
    fn call_inner(
        &self,
        args: Value,
        store: Option<Store>,
        cancel: Option<CancelToken>,
        images: Arc<Mutex<Vec<harness_types::ToolImage>>>,
    ) -> std::result::Result<Value, ToolsError> {
        if !self.enabled {
            return Err(ToolsError::CapabilityUnsupported("browser disabled for this session".into()));
        }
        requested_domains(&args, self.root.as_deref()).map_err(ToolsError::InvalidArgument)?;
        let cancel = cancel.unwrap_or_default();
        if cancel.is_cancelled() {
            return Err(ToolsError::Cancelled("browser cancelled".into()));
        }
        let (reply, rx) = mpsc::channel();
        let wake_tx = reply.clone();
        let _cancel_guard = cancel.on_cancel(move || {
            let _ = wake_tx.send(Reply::Wake);
        });
        let started = Arc::new(AtomicBool::new(false));
        let limit = self.lease.service.limits.call;
        self.lease
            .service
            .tx
            .send(BrowserMessage::Call(Request {
                images: images.clone(),
                session: self.lease.id,
                steps: args["steps"].as_array().unwrap().clone(),
                allowed: self.approved.lock().unwrap().clone(),
                store,
                deadline: Instant::now() + limit,
                cancel: cancel.clone(),
                started: started.clone(),
                reply,
                close: false,
                root: self.root.clone(),
            }))
            .map_err(|_| ToolsError::CapabilityUnsupported("browser service stopped".into()))?;
        let deadline = Instant::now() + limit + Duration::from_millis(500);
        let mut completed = json!([]);
        let mut cancel_grace_deadline: Option<Instant> = None;
        loop {
            let now = Instant::now();
            let effective_deadline = cancel_grace_deadline.map_or(deadline, |g| g.min(deadline));
            let wait = effective_deadline.saturating_duration_since(now);
            match rx.recv_timeout(wait) {
                Ok(Reply::Progress(v)) => completed = v["completed"].clone(),
                Ok(Reply::Done(v)) => return Ok(v),
                Ok(Reply::Cancelled) => {
                    return Err(ToolsError::Cancelled("browser cancelled".into()));
                }
                Ok(Reply::Wake) => {
                    if !started.load(Ordering::Acquire) {
                        return Err(ToolsError::Cancelled("browser cancelled".into()));
                    }
                    cancel_grace_deadline.get_or_insert_with(|| Instant::now() + Duration::from_millis(500));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if cancel.is_cancelled() {
                        return Err(ToolsError::Cancelled("browser cancelled".into()));
                    }
                    if Instant::now() >= deadline {
                        cancel.cancel();
                        return Ok(
                            json!({"completed":completed,"error":"Browser queue deadline exceeded; current step execution state uncertain; do not replay automatically"}),
                        );
                    }
                    return Err(ToolsError::CapabilityUnsupported("browser service stopped".into()));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if cancel.is_cancelled() {
                        if completed.as_array().is_none_or(|a| a.is_empty()) {
                            return Err(ToolsError::Cancelled("browser cancelled".into()));
                        }
                        return Ok(
                            json!({"completed":completed,"error":"Cancelled; completed steps retained; current step may have executed, do not replay automatically"}),
                        );
                    }
                    cancel.cancel();
                    return Ok(
                        json!({"completed":completed,"error":"Browser queue deadline exceeded; current step execution state uncertain; do not replay automatically"}),
                    );
                }
            }
        }
    }
}

fn not_started(limit: Duration) -> String {
    format!(
        "the browser did not start within {} s, so no step was done. The machine is probably overloaded: wait a moment, then send the same call again.",
        limit.as_secs()
    )
}

struct Browser {
    cdp: Cdp,
    process: process::Process,
    profile: PathBuf,
    pages: HashMap<String, page::Page>,
    active: HashMap<u64, String>,
    headed: bool,
    limits: Limits,
}
impl Browser {
    async fn start(
        profile: PathBuf,
        headed: bool,
        keeper: Option<Arc<dyn KeeperProcesses>>,
        limits: Limits,
    ) -> Result<Self> {
        page::prune_screenshots_dir(
            &profile.join("screenshots"),
            page::MAX_SCREENSHOT_FILES,
            page::MAX_SCREENSHOT_BYTES,
            None,
        );
        let process = process::Process::spawn(&profile, headed, keeper).await?;
        let mut guard = process::Starting(Some(process));
        let process = guard.0.as_mut().unwrap();
        let endpoint = process.endpoint(&profile).await?;
        let cdp = Cdp::connect(&endpoint, limits.answer(), Default::default(), Default::default()).await?;
        Self::configure(&cdp).await?;
        Ok(Self {
            cdp,
            process: guard.0.take().unwrap(),
            profile,
            pages: Default::default(),
            active: Default::default(),
            headed,
            limits,
        })
    }
    async fn configure(cdp: &Cdp) -> Result<()> {
        cdp.call(None, "Browser.setDownloadBehavior", json!({"behavior":"deny"})).await?;
        cdp.call(None, "Target.setDiscoverTargets", json!({"discover":true})).await?;
        cdp.call(None, "Target.setAutoAttach", json!({"autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true}))
            .await?;
        Ok(())
    }
    /// The browser writes its cookies on the way out. One that is ended before that forgets the login that the user has
    /// just made, and on a busy machine it needs seconds.
    async fn shutdown(&mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(1), self.cdp.call(None, "Browser.close", json!({}))).await;
        let limit = Instant::now() + Duration::from_secs(10);
        while self.process.alive() && Instant::now() < limit {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if self.process.keeper().is_some() {
            self.process.terminate();
        }
    }
    async fn close_session(&mut self, owner: u64) {
        let targets: Vec<_> = self.pages.iter().filter(|(_, p)| p.owner == owner).map(|(id, _)| id.clone()).collect();
        for id in targets {
            if let Some(page) = self.pages.remove(&id) {
                let mut e = self.cdp.events.lock().unwrap();
                e.roots.remove(&page.sid);
            }
            let _ = self.cdp.call(None, "Target.closeTarget", json!({"targetId":id})).await;
        }
        self.active.remove(&owner);
    }
    fn notices(&self, owner: u64) -> Vec<Value> {
        let sids: HashSet<_> = self.pages.values().filter(|p| p.owner == owner).map(|p| p.sid.clone()).collect();
        let mut e = self.cdp.events.lock().unwrap();
        let mut mine = Vec::new();
        e.notices.retain(|v| {
            if v["session"].as_str().is_some_and(|s| sids.contains(s)) {
                mine.push(v.clone());
                false
            } else {
                true
            }
        });
        mine
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_profile_follows_instance_home() {
        fn env<'a>(pairs: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<std::ffi::OsString> + 'a {
            move |key| pairs.iter().find(|(k, _)| *k == key).map(|(_, v)| std::ffi::OsString::from(v))
        }
        let user = [("USERPROFILE", "u"), ("HOME", "u")];
        assert_eq!(profile_from(env(&user)), Some(PathBuf::from("u").join(".harness").join("browser-profile")));
        let moved = [("HARNESS_HOME", "h2"), ("USERPROFILE", "u"), ("HOME", "u")];
        assert_eq!(profile_from(env(&moved)), Some(PathBuf::from("h2").join("browser-profile")));
        let explicit = [("HARNESS_BROWSER_PROFILE", "p"), ("HARNESS_HOME", "h2")];
        assert_eq!(profile_from(env(&explicit)), Some(PathBuf::from("p")));
        let empty = [("HARNESS_BROWSER_PROFILE", ""), ("HARNESS_HOME", ""), ("HOME", "u")];
        assert_eq!(profile_from(env(&empty)), profile_from(env(&user)), "an empty variable is none");
        assert_eq!(profile_from(env(&[])), None);
    }

    #[test]
    fn call_inner_honors_cancel_token_in_queue_wait() {
        // Hold the receiving end without draining so the request stays queued.
        let (tx, _rx) = channel::unbounded_channel::<BrowserMessage>();
        let service = BrowserService {
            tx,
            local_process_active: Arc::new(AtomicBool::new(false)),
            owners: Arc::new(Mutex::new(HashMap::new())),
            limits: LIMITS,
        };
        let session = service.session(true);
        let cancel = CancelToken::new();
        let cancel_bg = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            cancel_bg.cancel();
        });
        let started = Instant::now();
        let err = session
            .call(json!({"steps":[{"action":"open","url":"about:blank"}]}), None, Some(cancel))
            .expect_err("queued browser call must abort on cancel");
        assert!(matches!(err, ToolsError::Cancelled(_)), "expected ToolsError::Cancelled, got {err:?}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "cancel in queue wait must return promptly, took {:?}",
            started.elapsed()
        );
    }
}
