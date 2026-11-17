//! Shared lazy browser service. Sync callers only wait on a bounded channel, never a gateway lock.
mod cdp;
mod page;
mod process;

use std::{collections::{HashMap, HashSet}, path::PathBuf, sync::{Arc, OnceLock, atomic::{AtomicU64, Ordering}, mpsc}, time::{Duration, Instant}};
use harness_store::Store;
use serde_json::{json, Value};
use tokio::sync::mpsc as channel;
use crate::{CancelToken, ToolsError};
use cdp::Cdp;

type Result<T> = std::result::Result<T, String>;
static SESSION_SEQ: AtomicU64 = AtomicU64::new(1);
static GLOBAL: OnceLock<BrowserService> = OnceLock::new();
const BATCH_BUDGET: Duration = Duration::from_secs(24);

pub fn valid_url(url: &str) -> Result<()> {
    if url == "about:blank" { return Ok(()); }
    let u = url::Url::parse(url).map_err(|e| e.to_string())?;
    if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none() || !u.username().is_empty() || u.password().is_some() {
        return Err("Only http, https and about:blank URLs without credentials are permitted".into());
    }
    Ok(())
}
pub fn domain(url: &str) -> Option<String> {
    url::Url::parse(url).ok()?.host_str().map(|s| s.to_ascii_lowercase())
}
pub fn requested_domains(args: &Value) -> Result<Vec<String>> {
    let steps = args["steps"].as_array().ok_or("browser requires a steps array")?;
    if steps.is_empty() || steps.len() > 64 { return Err("browser requires 1..64 steps".into()); }
    let mut domains = Vec::new();
    for s in steps {
        if s["action"] == "open" {
            let u = s["url"].as_str().ok_or("open requires url")?;
            valid_url(u)?;
            if let Some(d) = domain(u) { if !domains.contains(&d) { domains.push(d); } }
        }
    }
    Ok(domains)
}
#[derive(Clone)]
pub struct BrowserService { tx: channel::UnboundedSender<Request> }
struct Request {
    session: u64, steps: Vec<Value>, allowed: HashSet<String>, store: Option<Store>,
    deadline: Instant, cancel: CancelToken, reply: mpsc::SyncSender<Value>, close: bool,
}
struct Lease { service: BrowserService, id: u64 }
impl Drop for Lease {
    fn drop(&mut self) {
        let (reply, _) = mpsc::sync_channel(1);
        let _ = self.service.tx.send(Request { session:self.id,steps:vec![],allowed:HashSet::new(),store:None,deadline:Instant::now()+BATCH_BUDGET,cancel:CancelToken::new(),reply,close:true });
    }
}
#[derive(Clone)]
pub struct BrowserSession {
    lease: Arc<Lease>,
    enabled: bool,
    approved: Arc<std::sync::Mutex<HashSet<String>>>,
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
                            let ms = step["timeout_ms"].as_u64().unwrap_or(8000).clamp(1,8000);
                            let budget = remaining.min(Duration::from_millis(ms));
                            if budget.is_zero() { error=Some("Batch timeout; completed steps retained".into()); break; }
                            let action = b.step(r.session,step,&r.allowed,r.store.as_ref());
                            let result = tokio::time::timeout(budget,action).await;
                            match result {
                                Ok(Ok(value)) => { if !value.is_null() { completed.push(json!({"step":index,"result":value})); } }
                                Ok(Err(e)) => { error=Some(e); break; }
                                Err(_) => {
                                    error=Some("Step timeout; completed steps retained; current step may have executed, do not replay automatically".into());
                                    // Interrupt possibly non-terminating JS; invalidate all references.
                                    for p in b.pages.values_mut() { p.refs.clear(); }
                                    for p in b.pages.values() { let _ = b.cdp.call(Some(&p.sid),"Runtime.terminateExecution",json!({})).await; }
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
    pub fn global() -> Self {
        GLOBAL.get_or_init(|| {
            let home=std::env::var_os("USERPROFILE").or_else(||std::env::var_os("HOME")).map(PathBuf::from).expect("home directory");
            Self::new(home.join(".harness/browser-profile"),Duration::from_secs(300))
        }).clone()
    }
    pub fn session(&self, enabled: bool) -> BrowserSession {
        BrowserSession { lease:Arc::new(Lease {service:self.clone(),id:SESSION_SEQ.fetch_add(1,Ordering::Relaxed)}),enabled,approved:Default::default() }
    }
}
impl BrowserSession {
    pub fn enabled(&self) -> bool { self.enabled }
    pub fn unapproved(&self, args: &Value) -> Result<Vec<String>> {
        let approved=self.approved.lock().unwrap();
        Ok(requested_domains(args)?.into_iter().filter(|d|!approved.contains(d)).collect())
    }
    pub fn approve(&self, domains: &[String]) { self.approved.lock().unwrap().extend(domains.iter().cloned()); }
    /// Caller must perform permission approval before calling; defaults do not auto-authorize domains.
    pub fn call(&self, args: Value, store: Option<Store>, cancel: Option<CancelToken>) -> std::result::Result<Value, ToolsError> {
        if !self.enabled { return Err(ToolsError::CapabilityUnsupported("browser disabled for this session".into())); }
        requested_domains(&args).map_err(ToolsError::InvalidArgument)?;
        let cancel=cancel.unwrap_or_default();
        if cancel.is_cancelled() { return Err(ToolsError::Cancelled("browser cancelled".into())); }
        let (reply,rx)=mpsc::sync_channel(1);
        self.lease.service.tx.send(Request {session:self.lease.id, steps:args["steps"].as_array().unwrap().clone(),allowed:self.approved.lock().unwrap().clone(),store,deadline:Instant::now()+BATCH_BUDGET,cancel:cancel.clone(),reply,close:false}).map_err(|_|ToolsError::CapabilityUnsupported("browser service stopped".into()))?;
        match rx.recv_timeout(BATCH_BUDGET+Duration::from_millis(500)) {
            Ok(v)=>Ok(v),
            Err(_)=>{cancel.cancel();Ok(json!({"completed":[],"error":"Browser queue deadline exceeded; execution state uncertain; do not replay automatically"}))}
        }
    }
}

struct Browser {
    cdp: Cdp,
    process: process::Process,
    profile: PathBuf,
    pages: HashMap<String,page::Page>,
    active: HashMap<u64,String>,
    headed: bool,
}
impl Browser {
    async fn start(profile: PathBuf, headed: bool) -> Result<Self> {
        let mut process=process::Process::spawn(&profile,headed)?;
        let endpoint=process.endpoint(&profile).await?;
        let cdp=Cdp::connect(&endpoint).await?;
        cdp.call(None,"Browser.setDownloadBehavior",json!({"behavior":"deny"})).await?;
        cdp.call(None,"Target.setDiscoverTargets",json!({"discover":true})).await?;
        Ok(Self {cdp,process,profile,pages:HashMap::new(),active:HashMap::new(),headed})
    }
    async fn shutdown(&mut self) {
        let _=self.cdp.call(None,"Browser.close",json!({})).await;
        for _ in 0..40 { if !self.process.alive() { break; } tokio::time::sleep(Duration::from_millis(50)).await; }
    }
    async fn close_session(&mut self, owner:u64) {
        let targets:Vec<_>=self.pages.iter().filter(|(_,p)|p.owner==owner).map(|(id,_)|id.clone()).collect();
        for id in targets { let _=self.cdp.call(None,"Target.closeTarget",json!({"targetId":id})).await; self.pages.remove(&id); }
        self.active.remove(&owner);
    }
    fn notices(&self, owner:u64) -> Vec<Value> {
        let sids:HashSet<_>=self.pages.values().filter(|p|p.owner==owner).map(|p|p.sid.clone()).collect();
        let mut e=self.cdp.events.lock().unwrap();
        let mut mine=Vec::new();
        e.notices.retain(|v| {if v["session"].as_str().is_some_and(|s|sids.contains(s)) {mine.push(v.clone());false}else{true}});
        mine
    }
}
