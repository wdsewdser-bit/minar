//! Shared lazy browser service. Sync callers only wait on a bounded channel, never a gateway lock.
mod cdp;
mod page;
pub(crate) use page::image_dimensions;
mod process;

use crate::{CancelToken, ToolsError};
use cdp::Cdp;
use harness_store::Store;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, OnceLock,
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc as channel;

type Result<T> = std::result::Result<T, String>;
static SESSION_SEQ: AtomicU64 = AtomicU64::new(1);
static REFERENCE_SEQ: AtomicU64 = AtomicU64::new(1);
static GLOBAL: OnceLock<BrowserService> = OnceLock::new();
const BATCH_BUDGET: Duration = Duration::from_secs(24);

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
    tx: channel::UnboundedSender<Request>,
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
}
impl Drop for Lease {
    fn drop(&mut self) {
        let (reply, _) = mpsc::channel();
        let _ = self.service.tx.send(Request {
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
        });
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
        let (tx, mut rx) = channel::unbounded_channel::<Request>();
        std::thread::Builder::new().name("harness-browser".into()).spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("browser runtime");
            rt.block_on(async move {
                let mut browser: Option<Browser> = None;
                loop {
                    let request = if browser.is_some() {
                        match tokio::time::timeout(idle,rx.recv()).await {
                            Ok(r) => r,
                            Err(_) => { if let Some(mut b) = browser.take() { b.shutdown().await; } continue; }
                        }
                    } else { rx.recv().await };
                    let Some(r) = request else { break; };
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
                    if browser.as_mut().is_some_and(|b| !b.process.alive()) { browser = None; }
                    let mut completed = Vec::new();
                    let mut error = None;
                    if browser.is_none() {
                        match tokio::time::timeout(Duration::from_secs(8),Browser::start(profile.clone(),false)).await {
                            Ok(Ok(b)) => browser=Some(b),
                            Ok(Err(e)) => error=Some(e),
                            Err(_) => error=Some("Browser startup timed out".into()),
                        }
                    }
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
            });
        }).expect("browser thread");
        Self { tx }
    }
    /// Explicit lifecycle barrier for isolated tests and instance shutdown.
    pub fn shutdown(&self) -> Value {
        let (reply, rx) = mpsc::channel();
        if self
            .tx
            .send(Request {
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
            })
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
                let home = std::env::var_os("USERPROFILE")
                    .or_else(|| std::env::var_os("HOME"))
                    .map(PathBuf::from)
                    .expect("home directory");
                Self::new(
                    std::env::var_os("HARNESS_BROWSER_PROFILE").map(PathBuf::from).unwrap_or_else(||home.join(".harness/browser-profile")),
                    Duration::from_secs(300),
                )
            })
            .clone()
    }
    pub fn session(&self, enabled: bool) -> BrowserSession {
        BrowserSession {
            lease: Arc::new(Lease {
                service: self.clone(),
                id: SESSION_SEQ.fetch_add(1, Ordering::Relaxed),
            }),
            enabled,
            approved: Default::default(),
            root: None,
        }
    }
}
impl BrowserSession {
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
            .send(Request {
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
            })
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
    async fn start(profile: PathBuf, headed: bool) -> Result<Self> {
        let mut process = process::Process::spawn(&profile, headed)?;
        let endpoint = process.endpoint(&profile).await?;
        let cdp = Cdp::connect(&endpoint).await?;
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
        Ok(Self {
            cdp,
            process,
            profile,
            pages: HashMap::new(),
            active: HashMap::new(),
            headed,
        })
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
