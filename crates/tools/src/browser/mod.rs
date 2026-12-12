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
pub fn valid_url_in(url: &str, root: Option<&std::path::Path>) -> Result<()> {
    if url == "about:blank" {
        return Ok(());
    }
    let u = url::Url::parse(url).map_err(|e| e.to_string())?;
    if u.scheme() == "file" {
        return check_file_url(&u, root);
    }
    if !matches!(u.scheme(), "http" | "https")
        || u.host_str().is_none()
        || !u.username().is_empty()
        || u.password().is_some()
    {
        return Err(
            "Only http, https, about:blank and workspace file URLs without credentials are permitted".into(),
        );
    }
    Ok(())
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
            valid_url_in(u, root)?;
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
pub struct BrowserCall { pub value: Value, pub images: Vec<harness_types::ToolImage> }
struct Request {
    images: Arc<std::sync::Mutex<Vec<harness_types::ToolImage>>>,
    session: u64,
    steps: Vec<Value>,
    allowed: HashSet<String>,
    store: Option<Store>,
    deadline: Instant,
    cancel: CancelToken,
    reply: mpsc::Sender<Value>,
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
            store: None,
            deadline: Instant::now() + BATCH_BUDGET,
            cancel: CancelToken::new(),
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
                            let _=r.reply.send(status);break;
                        }
                        if let Some(b) = browser.as_mut() { b.close_session(r.session).await; }
                        continue;
                    }
                    if r.cancel.is_cancelled() || Instant::now() >= r.deadline { continue; }
                    if browser.as_mut().is_some_and(|b| b.process.exited()) { browser = None; }
                    let mut completed = Vec::new();
                    let mut error = None;
                    if browser.is_none() {
                        active.store(keeper.is_none(), Ordering::Release);
                        match tokio::time::timeout(Duration::from_secs(8),Browser::start(profile.clone(),false,keeper.clone())).await {
                            Ok(Ok(b)) => browser=Some(b),
                            Ok(Err(e)) => error=Some(e),
                            Err(_) => error=Some("Browser startup timed out".into()),
                        }
                    }
                    active.store(keeper.is_none() && browser.is_some(), Ordering::Release);
                    if let Some(b) = browser.as_mut() {
                        for (index,step) in r.steps.iter().enumerate() {
                            if r.cancel.is_cancelled() { error=Some("Cancelled; completed steps retained".into()); break; }
                            let remaining = r.deadline.saturating_duration_since(Instant::now());
                            let cap=if step["action"]=="show_window" {12000}else{8000};
                            let ms = step["timeout_ms"].as_u64().unwrap_or(cap).clamp(1,cap);
                            let budget = remaining.min(Duration::from_millis(ms));
                            if budget.is_zero() { error=Some("Batch timeout; completed steps retained".into()); break; }
                            b.set_root(r.root.clone());
                            let action = b.step(r.session,step,&r.allowed,r.store.as_ref(),&r.images);
                            let cancelled=async {loop {if r.cancel.is_cancelled(){break;}tokio::time::sleep(Duration::from_millis(20)).await;}};
                            let result = tokio::select! {result=tokio::time::timeout(budget,action)=>result.map_err(|_|"Step timeout"), _=cancelled=>Err("Cancelled")};
                            match result {
                                Ok(Ok(value)) => {
                                    if !value.is_null() { completed.push(json!({"step":index,"result":value})); }
                                    if r.reply.send(json!({"_progress":true,"completed":completed})).is_err() { break; }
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
                        let notices = b.notices(r.session);
                        let _ = r.reply.send(json!({"completed":completed,"error":error,"notices":notices}));
                    } else { let _ = r.reply.send(json!({"completed":completed,"error":error})); }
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
                store: None,
                deadline: Instant::now() + BATCH_BUDGET,
                cancel: CancelToken::new(),
                reply,
                close: true,
            root: None,
            }))
            .is_err()
        {
            return json!({"cleanup_complete":true});
        }
        rx.recv_timeout(Duration::from_secs(12))
            .unwrap_or_else(|_| json!({"cleanup_complete":false}))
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
        BrowserSession {lease, enabled, approved:owner.approved.clone(), root:None}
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
        Ok(requested_domains_in(args, self.root.as_deref())?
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
        requested_domains_in(&args, self.root.as_deref()).map_err(ToolsError::InvalidArgument)?;
        let cancel = cancel.unwrap_or_default();
        if cancel.is_cancelled() {
            return Err(ToolsError::Cancelled("browser cancelled".into()));
        }
        let (reply, rx) = mpsc::channel();
        self.lease
            .service
            .tx
            .send(BrowserMessage::Call(Request {
                images: images.clone(),
                 session: self.lease.id,
                steps: args["steps"].as_array().unwrap().clone(),
                allowed: self.approved.lock().unwrap().clone(),
                store,
                deadline: Instant::now() + BATCH_BUDGET,
                cancel: cancel.clone(),
                reply,
                close: false,
                root: self.root.clone(),
            }))
            .map_err(|_| ToolsError::CapabilityUnsupported("browser service stopped".into()))?;
        let deadline = Instant::now() + BATCH_BUDGET + Duration::from_millis(500);
        let mut completed = json!([]);
        loop {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(v) if v["_progress"] == true => completed = v["completed"].clone(),
                Ok(v) => return Ok(v),
                Err(_) => {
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
        let process = process::Process::spawn(&profile, headed, keeper)?;
        let mut guard = process::Starting(Some(process));
        let process = guard.0.as_mut().unwrap();
        let endpoint = process.endpoint(&profile).await?;
        let cdp = Cdp::connect(&endpoint, Default::default(), None).await?;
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
            let _ = self
                .cdp
                .call(None, "Target.closeTarget", json!({"targetId":id}))
                .await;
            self.pages.remove(&id);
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
}
