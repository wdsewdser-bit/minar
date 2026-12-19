//! Shared lazy browser service. Sync callers only wait on a bounded channel, never a gateway lock.
mod cdp;
mod page;
pub(crate) use page::image_dimensions;
mod process;
mod handoff;
pub use handoff::BrowserHandoff;
use harness_process::keeper::KeeperProcesses;

use crate::{CancelToken, ToolsError};
use cdp::Cdp;
use harness_store::Store;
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
const BATCH_BUDGET: Duration = Duration::from_secs(24);

/// Each instance owns its profile: HARNESS_BROWSER_PROFILE, else `<HARNESS_HOME or ~/.harness>/browser-profile`.
pub fn default_profile() -> Option<PathBuf> {
    profile_from(|key| std::env::var_os(key))
}
fn profile_from(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    if let Some(profile) = var("HARNESS_BROWSER_PROFILE") {
        return Some(profile.into());
    }
    var("HARNESS_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            var("USERPROFILE")
                .or_else(|| var("HOME"))
                .map(|home| PathBuf::from(home).join(".harness"))
        })
        .map(|home| home.join("browser-profile"))
}

pub fn valid_url(url: &str) -> Result<()> {
    valid_url_in(url, None)
}
/// file: URLs are allowed only when `root` is set and the canonical target lies inside it.
/// Blocks loopback, RFC1918 private, link-local, unique-local, unspecified, IPv4-mapped IPv6,
/// and cloud metadata SSRF targets.
pub fn valid_url_in(url: &str, root: Option<&std::path::Path>) -> Result<()> {
    valid_url_with_policy(url, root, None)
}
pub(super) fn valid_url_with_policy(
    url: &str,
    root: Option<&std::path::Path>,
    allowed_local: Option<&HashSet<(String, u16)>>,
) -> Result<()> {
    if url == "about:blank" {
        return Ok(());
    }
    let u = url::Url::parse(url).map_err(|e| e.to_string())?;
    if u.scheme() == "file" {
        return check_file_url(&u, root);
    }
    if !matches!(u.scheme(), "http" | "https")
        || u.host().is_none()
        || !u.username().is_empty()
        || u.password().is_some()
    {
        return Err(
            "Only http, https, about:blank and workspace file URLs without credentials are permitted".into(),
        );
    }
    let host = u.host().expect("checked host above");
    if is_ssrf_host(&host) {
        let host_str = u.host_str().unwrap_or("").to_ascii_lowercase();
        let port = u.port_or_known_default().unwrap_or(0);
        let explicitly_allowed = is_loopback_host(&host)
            && allowed_local.is_some_and(|set| set.contains(&(host_str.clone(), port)));
        if !explicitly_allowed {
            return Err(format!(
                "Blocked private, loopback, or metadata URL host: {host_str}"
            ));
        }
    }
    Ok(())
}
fn is_ssrf_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || a == 0
        || ip.is_broadcast()
        || ip.is_multicast()
        || (a == 100 && (64..=127).contains(&b))
}
fn is_ssrf_ipv6(ip: std::net::Ipv6Addr) -> bool {
    let seg0 = ip.segments()[0];
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (seg0 & 0xffc0) == 0xfe80
        || (seg0 & 0xfe00) == 0xfc00
        || ip.to_ipv4_mapped().is_some()
        || ip.to_ipv4().is_some_and(is_ssrf_ipv4)
}
fn is_loopback_host(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Ipv4(v4) => v4.is_loopback(),
        url::Host::Ipv6(v6) => v6.is_loopback(),
        url::Host::Domain(d) => {
            let h = d.trim_end_matches('.').to_ascii_lowercase();
            h == "localhost" || h.ends_with(".localhost")
        }
    }
}
fn is_ssrf_host(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Ipv4(v4) => is_ssrf_ipv4(*v4),
        url::Host::Ipv6(v6) => is_ssrf_ipv6(*v6),
        url::Host::Domain(d) => {
            let h = d.trim_end_matches('.').to_ascii_lowercase();
            if h.is_empty()
                || h == "localhost"
                || h.ends_with(".localhost")
                || h == "localhost.localdomain"
                || h == "ip6-localhost"
                || h == "ip6-loopback"
                || h == "metadata.google.internal"
                || h.ends_with(".metadata.google.internal")
                || h == "metadata.goog"
                || h.ends_with(".metadata.goog")
            {
                return true;
            }
            if let Ok(ip) = h.parse::<std::net::IpAddr>() {
                return match ip {
                    std::net::IpAddr::V4(v4) => is_ssrf_ipv4(v4),
                    std::net::IpAddr::V6(v6) => is_ssrf_ipv6(v6),
                };
            }
            false
        }
    }
}
fn check_file_url(u: &url::Url, root: Option<&std::path::Path>) -> Result<()> {
    let root = root.ok_or("file URLs are not permitted without a workspace root")?;
    // file://host/... (UNC) is refused before any filesystem access.
    if u.host_str().is_some_and(|h| !h.is_empty()) || !u.username().is_empty() || u.password().is_some() {
        return Err("file URLs with a host are not permitted".into());
    }
    let root = std::fs::canonicalize(root).map_err(|e| format!("workspace root unavailable: {e}"))?;
    let path = u.to_file_path().map_err(|_| "invalid file URL".to_string())?;
    let target = std::fs::canonicalize(&path)
        .map_err(|_| "file URL does not resolve to an existing file".to_string())?;
    if !target.starts_with(&root) {
        return Err("file URL is outside the workspace".into());
    }
    Ok(())
}
pub fn domain(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    if u.scheme() == "file" {
        return None;
    }
    u.host_str().map(|s| s.to_ascii_lowercase())
}
pub fn requested_domains(args: &Value) -> Result<Vec<String>> {
    requested_domains_in(args, None)
}
pub fn requested_domains_in(args: &Value, root: Option<&std::path::Path>) -> Result<Vec<String>> {
    requested_domains_with_policy(args, root, None)
}
fn requested_domains_with_policy(
    args: &Value,
    root: Option<&std::path::Path>,
    allowed_local: Option<&HashSet<(String, u16)>>,
) -> Result<Vec<String>> {
    let steps = args["steps"]
        .as_array()
        .ok_or("browser requires a steps array")?;
    if steps.is_empty() || steps.len() > 64 {
        return Err("browser requires 1..64 steps".into());
    }
    let mut domains = Vec::new();
    for s in steps {
        if s["action"] == "open" {
            let u = s["url"].as_str().ok_or("open requires url")?;
            valid_url_with_policy(u, root, allowed_local)?;
            if let Some(d) = domain(u) {
                if !domains.contains(&d) {
                    domains.push(d);
                }
            }
        }
    }
    Ok(domains)
}
#[derive(Clone)]
pub struct BrowserService {
    tx: channel::UnboundedSender<BrowserMessage>,
    local_process_active: Arc<AtomicBool>,
    // Named sessions are needed only by the opt-in keeper service.
    owners: Arc<Mutex<HashMap<String, NamedOwner>>>,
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
struct CancelHookGuard {
    cancel: CancelToken,
    hook_id: Option<u64>,
}
impl Drop for CancelHookGuard {
    fn drop(&mut self) {
        if let Some(id) = self.hook_id.take() {
            self.cancel.unregister_abort_hook(id);
        }
    }
}
pub struct BrowserCall { pub value: Value, pub images: Vec<harness_types::ToolImage> }
struct Request {
    images: Arc<std::sync::Mutex<Vec<harness_types::ToolImage>>>,
    session: u64,
    steps: Vec<Value>,
    allowed: HashSet<String>,
    allowed_local: HashSet<(String, u16)>,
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
            if owners.get(name).is_some_and(|e| e.id == self.id && e.lease.strong_count()==0) { owners.remove(name); }
        }
        let (reply, _) = mpsc::channel();
        let _ = self.service.tx.send(BrowserMessage::Call(Request {
            images: Arc::new(std::sync::Mutex::new(Vec::new())),
            session: self.id,
            steps: vec![],
            allowed: HashSet::new(),
            allowed_local: HashSet::new(),
            store: None,
            deadline: Instant::now() + BATCH_BUDGET,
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
    approved: Arc<std::sync::Mutex<HashSet<String>>>,
    allowed_local: Arc<std::sync::Mutex<HashSet<(String, u16)>>>,
    root: Option<PathBuf>,
}
impl BrowserService {
    /// Custom profile/idle settings are for isolated tests; production uses global().
    pub fn new(profile: PathBuf, idle: Duration) -> Self {
        Self::make(profile, idle, None)
    }
    pub fn new_with_keeper(profile: PathBuf, idle: Duration, keeper: Arc<dyn KeeperProcesses>) -> Self {
        Self::make(profile, idle, Some(keeper))
    }
    fn make(profile: PathBuf, idle: Duration, keeper: Option<Arc<dyn KeeperProcesses>>) -> Self {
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
                    let hook_id = r.cancel.register_abort_hook(move || notify_hook.notify_waiters());
                    let _cancel_guard = CancelHookGuard { cancel: r.cancel.clone(), hook_id };
                    if browser.as_mut().is_some_and(|b| b.process.exited()) { browser = None; }
                    let mut completed = Vec::new();
                    let mut error = None;
                    let mut cancelled_before_step = false;
                    if browser.is_none() {
                        active.store(keeper.is_none(), Ordering::Release);
                        let start_fut = tokio::time::timeout(
                            Duration::from_secs(8),
                            Browser::start(profile.clone(), false, keeper.clone()),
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
                                Err(_) => error = Some("Browser startup timed out".into()),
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
                        b.set_session_context(r.session, r.root.as_deref(), &r.allowed_local);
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
                            let cap=if step["action"]=="show_window" {12000}else{8000};
                            let ms = step["timeout_ms"].as_u64().unwrap_or(cap).clamp(1,cap);
                            let budget = remaining.min(Duration::from_millis(ms));
                            if budget.is_zero() { error=Some("Batch timeout; completed steps retained".into()); break; }
                            let action = b.step(r.session,step,&r.allowed,r.root.as_deref(),&r.allowed_local,r.store.as_ref(),&r.images);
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
        Self { tx, owners, local_process_active }
    }
    /// Explicit lifecycle barrier for isolated tests and instance shutdown.
    pub fn shutdown(&self) -> Value {
        let (reply, rx) = mpsc::channel();
        if self
            .tx
            .send(BrowserMessage::Call(Request {
                images: Arc::new(std::sync::Mutex::new(Vec::new())),
                session: 0,
                steps: vec![],
                allowed: HashSet::new(),
                allowed_local: HashSet::new(),
                store: None,
                deadline: Instant::now() + BATCH_BUDGET,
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
        match rx.recv_timeout(Duration::from_secs(12)) {
            Ok(Reply::Done(v)) => v,
            _ => json!({"cleanup_complete":false}),
        }
    }
    pub fn global() -> Self {
        GLOBAL
            .get_or_init(|| {
                Self::new(
                    default_profile().expect("home directory"),
                    Duration::from_secs(300),
                )
            })
            .clone()
    }
    /// Stable logical owner used for restored gateways; CDP session ids are ephemeral.
    pub fn session_for(&self, name: &str, enabled: bool) -> BrowserSession {
        let mut owners = self.owners.lock().unwrap();
        let owner = owners.entry(name.to_owned()).or_insert_with(|| NamedOwner {
            id: SESSION_SEQ.fetch_add(1,Ordering::Relaxed), lease: Weak::new(), approved: Default::default(),
        });
        let lease = owner.lease.upgrade().unwrap_or_else(|| {
            let lease = Arc::new(Lease {service:self.clone(),id:owner.id,name:Some(name.into())});
            owner.lease = Arc::downgrade(&lease);
            lease
        });
        BrowserSession {lease, enabled, approved:owner.approved.clone(), allowed_local: Default::default(), root:None}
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
        self.tx.send(BrowserMessage::Restore(state,reply)).map_err(|_| "browser service stopped")?;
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
            allowed_local: Default::default(),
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
    /// Explicitly allow a specific loopback test fixture origin (e.g. `http://127.0.0.1:PORT`).
    /// Never permits RFC1918 private networks or cloud metadata targets.
    pub fn with_allowed_local_origin(self, origin_url: &str) -> Self {
        if let Ok(u) = url::Url::parse(origin_url) {
            if matches!(u.scheme(), "http" | "https")
                && u.host().is_some_and(|h| is_loopback_host(&h))
            {
                if let (Some(host), Some(port)) = (u.host_str(), u.port_or_known_default()) {
                    self.allowed_local
                        .lock()
                        .unwrap()
                        .insert((host.to_ascii_lowercase(), port));
                }
            }
        }
        self
    }
    pub fn enabled(&self) -> bool {
        self.enabled
    }
    pub fn unapproved(&self, args: &Value) -> Result<Vec<String>> {
        let approved = self.approved.lock().unwrap();
        let local = self.allowed_local.lock().unwrap();
        Ok(requested_domains_with_policy(args, self.root.as_deref(), Some(&local))?
            .into_iter()
            .filter(|d| !approved.contains(d))
            .collect())
    }
    pub fn approve(&self, domains: &[String]) {
        self.approved
            .lock()
            .unwrap()
            .extend(domains.iter().cloned());
    }
    /// Caller must perform permission approval before calling; defaults do not auto-authorize domains.
    pub fn call(&self,args:Value,store:Option<Store>,cancel:Option<CancelToken>)->std::result::Result<Value,ToolsError>{
        Ok(self.call_with_images(args,store,cancel)?.value)
    }
    pub fn call_with_images(&self,args:Value,store:Option<Store>,cancel:Option<CancelToken>)->std::result::Result<BrowserCall,ToolsError>{
        let images=Arc::new(std::sync::Mutex::new(Vec::new()));
        let value=self.call_inner(args,store,cancel,images.clone())?;
        let images=images.lock().unwrap().clone();
        Ok(BrowserCall{value,images})
    }
    fn call_inner(&self,args:Value,store:Option<Store>,cancel:Option<CancelToken>,images:Arc<std::sync::Mutex<Vec<harness_types::ToolImage>>>)->std::result::Result<Value,ToolsError>{
        if !self.enabled {
            return Err(ToolsError::CapabilityUnsupported(
                "browser disabled for this session".into(),
            ));
        }
        let local_allowed = self.allowed_local.lock().unwrap().clone();
        requested_domains_with_policy(&args, self.root.as_deref(), Some(&local_allowed))
            .map_err(ToolsError::InvalidArgument)?;
        let cancel = cancel.unwrap_or_default();
        if cancel.is_cancelled() {
            return Err(ToolsError::Cancelled("browser cancelled".into()));
        }
        let (reply, rx) = mpsc::channel();
        let wake_tx = reply.clone();
        let hook_id = cancel.register_abort_hook(move || {
            let _ = wake_tx.send(Reply::Wake);
        });
        let _cancel_guard = CancelHookGuard { cancel: cancel.clone(), hook_id };
        let started = Arc::new(AtomicBool::new(false));
        self.lease
            .service
            .tx
            .send(BrowserMessage::Call(Request {
                images: images.clone(),
                session: self.lease.id,
                steps: args["steps"].as_array().unwrap().clone(),
                allowed: self.approved.lock().unwrap().clone(),
                allowed_local: local_allowed,
                store,
                deadline: Instant::now() + BATCH_BUDGET,
                cancel: cancel.clone(),
                started: started.clone(),
                reply,
                close: false,
                root: self.root.clone(),
            }))
            .map_err(|_| ToolsError::CapabilityUnsupported("browser service stopped".into()))?;
        let deadline = Instant::now() + BATCH_BUDGET + Duration::from_millis(500);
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

struct Browser {
    cdp: Cdp,
    process: process::Process,
    profile: PathBuf,
    pages: HashMap<String, page::Page>,
    active: HashMap<u64, String>,
    headed: bool,
}
impl Browser {
    async fn start(profile: PathBuf, headed: bool, keeper: Option<Arc<dyn KeeperProcesses>>) -> Result<Self> {
        page::prune_screenshots_dir(
            &profile.join("screenshots"),
            page::MAX_SCREENSHOT_FILES,
            page::MAX_SCREENSHOT_BYTES,
            None,
        );
        let process = process::Process::spawn(&profile, headed, keeper)?;
        let mut guard = process::Starting(Some(process));
        let process = guard.0.as_mut().unwrap();
        let endpoint = process.endpoint(&profile).await?;
        let cdp = Cdp::connect(&endpoint, Default::default(), Default::default()).await?;
        Self::configure(&cdp).await?;
        Ok(Self {cdp, process:guard.0.take().unwrap(), profile, pages:Default::default(), active:Default::default(), headed})
    }
    async fn configure(cdp: &Cdp) -> Result<()> {
        cdp.call(
            None,
            "Browser.setDownloadBehavior",
            json!({"behavior":"deny"}),
        )
        .await?;
        cdp.call(None, "Target.setDiscoverTargets", json!({"discover":true}))
            .await?;
        cdp.call(
            None,
            "Target.setAutoAttach",
            json!({"autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true}),
        )
        .await?;
        Ok(())
    }
    async fn shutdown(&mut self) {
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            self.cdp.call(None, "Browser.close", json!({})),
        )
        .await;
        for _ in 0..40 {
            if !self.process.alive() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if self.process.keeper().is_some() { self.process.terminate(); }
    }
    async fn close_session(&mut self, owner: u64) {
        let targets: Vec<_> = self
            .pages
            .iter()
            .filter(|(_, p)| p.owner == owner)
            .map(|(id, _)| id.clone())
            .collect();
        for id in targets {
            if let Some(page) = self.pages.remove(&id) {
                let mut e = self.cdp.events.lock().unwrap();
                e.roots.remove(&page.sid);
                e.local_allowed.remove(&page.sid);
            }
            let _ = self
                .cdp
                .call(None, "Target.closeTarget", json!({"targetId":id}))
                .await;
        }
        self.active.remove(&owner);
    }
    fn notices(&self, owner: u64) -> Vec<Value> {
        let sids: HashSet<_> = self
            .pages
            .values()
            .filter(|p| p.owner == owner)
            .map(|p| p.sid.clone())
            .collect();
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
            move |key| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| std::ffi::OsString::from(v))
            }
        }
        let user = [("USERPROFILE", "u"), ("HOME", "u")];
        assert_eq!(
            profile_from(env(&user)),
            Some(PathBuf::from("u").join(".harness").join("browser-profile"))
        );
        let moved = [("HARNESS_HOME", "h2"), ("USERPROFILE", "u"), ("HOME", "u")];
        assert_eq!(
            profile_from(env(&moved)),
            Some(PathBuf::from("h2").join("browser-profile"))
        );
        let explicit = [("HARNESS_BROWSER_PROFILE", "p"), ("HARNESS_HOME", "h2")];
        assert_eq!(profile_from(env(&explicit)), Some(PathBuf::from("p")));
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
            .call(
                json!({"steps":[{"action":"open","url":"about:blank"}]}),
                None,
                Some(cancel),
            )
            .expect_err("queued browser call must abort on cancel");
        assert!(
            matches!(err, ToolsError::Cancelled(_)),
            "expected ToolsError::Cancelled, got {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cancel in queue wait must return promptly, took {:?}",
            started.elapsed()
        );
    }
}
