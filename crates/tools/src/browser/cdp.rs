//! Bounded CDP transport. One reader task handles unsolicited events even while idle.
use super::{domain, is_loopback_host, is_ssrf_ip, valid_url_with_policy, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::IpAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, Notify};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachState {
    Pending,
    Ready,
    Failed(String),
}

#[derive(Default)]
pub struct Events {
    pub epochs: HashMap<String, u64>,
    pub attached: HashMap<String, (String, String, AttachState)>, // target -> (session, opener, state)
    pub allowed: HashMap<String, HashSet<String>>,
    pub roots: HashMap<String, PathBuf>,
    pub closed: bool,
    pub notices: VecDeque<Value>,
    pub console: HashMap<String, VecDeque<Value>>,
    pub network: HashMap<String, VecDeque<Value>>,
}
pub struct Cdp {
    tx: mpsc::UnboundedSender<(
        String,
        Value,
        Option<String>,
        oneshot::Sender<Result<Value>>,
    )>,
    task: tokio::task::JoinHandle<()>,
    pub events: Arc<Mutex<Events>>,
    pub notify: Arc<Notify>,
}
fn push(q: &mut VecDeque<Value>, v: Value) {
    let encoded = v.to_string();
    let v = if encoded.len() > 8192 {
        json!({"truncated":true,"preview":encoded.chars().take(2048).collect::<String>()})
    } else {
        v
    };
    if q.len() >= 100 {
        q.pop_front();
    }
    q.push_back(v);
}
fn proceed(request: &Value) -> (&'static str, Value) {
    ("Fetch.continueRequest", json!({"requestId":request}))
}
fn block(
    e: &mut Events,
    sid: &str,
    url: &str,
    request: &Value,
    reason: &str,
) -> (&'static str, Value) {
    push(
        &mut e.notices,
        json!({"session":sid,"blocked_url":url,"reason":reason}),
    );
    (
        "Fetch.failRequest",
        json!({"requestId":request,"errorReason":"BlockedByClient"}),
    )
}
/// The host of `url`, if it is a name whose address is not known yet.
fn lookup_name(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    let host = url.host()?;
    match &host {
        url::Host::Domain(name) if !is_loopback_host(&host) => Some((*name).to_owned()),
        _ => None,
    }
}
/// An address behind `name` that a URL could not use directly. Asked again for every request,
/// because a name can move to a private address after its page has loaded (DNS rebinding). The
/// browser still does its own lookup, so a DNS server that answers the two differently gets
/// through. No answer is no objection: the browser may use a proxy, and otherwise cannot
/// connect either.
async fn private_address(name: &str) -> Option<IpAddr> {
    let found = tokio::time::timeout(Duration::from_secs(1), lookup(name))
        .await
        .ok()?
        .ok()?;
    found.into_iter().find(|ip| is_ssrf_ip(*ip))
}
#[cfg(not(test))]
async fn lookup(name: &str) -> std::io::Result<Vec<IpAddr>> {
    Ok(tokio::net::lookup_host((name, 0))
        .await?
        .map(|a| a.ip())
        .collect())
}
/// Unit tests stay off the network.
#[cfg(test)]
async fn lookup(name: &str) -> std::io::Result<Vec<IpAddr>> {
    let public = [93, 184, 215, 14].into();
    Ok(if name == "private.test" {
        vec![public, [10, 0, 0, 5].into()]
    } else {
        vec![public]
    })
}
impl Cdp {
    pub async fn connect(
        endpoint: &str,
        known_domains: HashMap<String, HashSet<String>>,
        known_roots: HashMap<String, PathBuf>,
    ) -> Result<Self> {
        let (socket, _) = tokio_tungstenite::connect_async(endpoint)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Self::with_socket(socket, known_domains, known_roots))
    }
    pub(super) fn with_socket<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static>(
        socket: tokio_tungstenite::WebSocketStream<S>,
        mut known_domains: HashMap<String, HashSet<String>>,
        mut known_roots: HashMap<String, PathBuf>,
    ) -> Self {
        let (mut sink, mut stream) = socket.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<(
            String,
            Value,
            Option<String>,
            oneshot::Sender<Result<Value>>,
        )>();
        let events = Arc::new(Mutex::new(Events::default()));
        let notify = Arc::new(Notify::new());
        let shared = events.clone();
        let shared_notify = notify.clone();
        let callback_tx = tx.clone();
        let task = tokio::spawn(async move {
            let mut id = 0u64;
            let mut pending = HashMap::<u64, oneshot::Sender<Result<Value>>>::new();
            loop {
                // Drop receivers whose deadline/cancellation has elapsed, including hung evals.
                pending.retain(|_, tx| !tx.is_closed());
                tokio::select! {
                    req = rx.recv() => {
                        let Some((method, params, session, reply)) = req else { break; };
                        if reply.is_closed() { continue; }
                        id += 1;
                        let mut msg = json!({"id":id,"method":method,"params":params});
                        if let Some(s) = session { msg["sessionId"] = json!(s); }
                        if sink.send(msg.to_string().into()).await.is_err() { break; }
                        pending.insert(id, reply);
                    }
                    msg = stream.next() => {
                        let Some(Ok(msg)) = msg else { break; };
                        let Ok(text) = msg.to_text() else { continue; };
                        let Ok(v) = serde_json::from_str::<Value>(text) else { continue; };
                        if let Some(n) = v["id"].as_u64() {
                            if let Some(reply) = pending.remove(&n) {
                                let result = if v.get("error").is_some() { Err(v["error"].to_string()) } else { Ok(v["result"].clone()) };
                                let _ = reply.send(result);
                            }
                            continue;
                        }
                        let sid = v["sessionId"].as_str().unwrap_or("").to_owned();
                        let method = v["method"].as_str().unwrap_or("");
                        let p = &v["params"];
                        if method == "Target.attachedToTarget" && p["targetInfo"]["type"] == "page" {
                            let target=p["targetInfo"]["targetId"].as_str().unwrap_or("").to_owned();
                            let session=p["sessionId"].as_str().unwrap_or("").to_owned();
                            let opener=p["targetInfo"]["openerId"].as_str().unwrap_or("").to_owned();
                            {
                                let mut e=shared.lock().unwrap();
                                // Restore policy by stable target id before Fetch.enable and debugger release.
                                let inherited=known_domains.remove(&target).or_else(||e.attached.get(&opener).and_then(|(s,_,_)|e.allowed.get(s)).cloned()).or_else(||known_domains.get(&opener).cloned()).unwrap_or_default();
                                e.allowed.insert(session.clone(),inherited);
                                let inherited_root = known_roots
                                    .remove(&target)
                                    .or_else(|| e.attached.get(&opener).and_then(|(s, _, _)| e.roots.get(s)).cloned())
                                    .or_else(|| known_roots.get(&opener).cloned());
                                if let Some(root) = inherited_root {
                                    e.roots.insert(session.clone(), root);
                                }
                                e.attached.insert(target.clone(),(session.clone(),opener,AttachState::Pending));
                            }
                            let tx=callback_tx.clone();
                            let state=shared.clone();
                            let init_notify=shared_notify.clone();
                            tokio::spawn(async move {
                                let init=async {
                                    for (method,params) in [
                                        ("Page.enable",json!({})), ("Runtime.enable",json!({})),
                                        ("Accessibility.enable",json!({})),
                                        ("Fetch.enable",json!({"patterns":[{"urlPattern":"*","requestStage":"Request"}]})),
                                        ("Runtime.runIfWaitingForDebugger",json!({}))
                                    ] {
                                        let (reply,rx)=oneshot::channel();
                                        tx.send((method.into(),params,Some(session.clone()),reply)).map_err(|_|"CDP closed")?;
                                        rx.await.map_err(|_|"CDP closed")??;
                                    }
                                    Ok::<(),String>(())
                                };
                                let attach_state = match tokio::time::timeout(Duration::from_secs(5),init).await {
                                    Ok(Ok(())) => AttachState::Ready,
                                    Ok(Err(err)) => AttachState::Failed(err),
                                    Err(_) => AttachState::Failed("CDP target initialization timed out".into()),
                                };
                                if let Some(entry)=state.lock().unwrap().attached.get_mut(&target){
                                    entry.2 = attach_state;
                                }
                                init_notify.notify_waiters();
                            });
                            continue;
                        }
                        let mut automatic = None;
                        let mut wake_waiters = false;
                        {
                            let mut e = shared.lock().expect("CDP events");
                            match method {
                                "Target.detachedFromTarget" => {
                                    if let Some(s)=p["sessionId"].as_str(){
                                        e.allowed.remove(s);
                                        e.roots.remove(s);
                                        e.epochs.remove(s);
                                        e.console.remove(s);
                                        e.network.remove(s);
                                        e.attached.retain(|_,(session,_,_)|session!=s);
                                        wake_waiters = true;
                                    }
                                }
                                "Page.frameNavigated" if p["frame"].get("parentId").is_none() => { *e.epochs.entry(sid.clone()).or_default() += 1; }
                                "Page.navigatedWithinDocument" => { *e.epochs.entry(sid.clone()).or_default() += 1; }
                                "Page.javascriptDialogOpening" => {
                                    push(&mut e.notices, json!({"session":sid,"dialog":p,"handled":"dismissed"}));
                                    automatic = Some(("Page.handleJavaScriptDialog", json!({"accept":false})));
                                }
                                "Fetch.requestPaused" => {
                                    let u = p["request"]["url"].as_str().unwrap_or("");
                                    let session_root = e.roots.get(&sid).map(|r| r.as_path());
                                    // Enforce URL validity (SSRF/scheme/workspace-file confinement) and domain allowlist on ALL resource types.
                                    let allowed = valid_url_with_policy(u, session_root, true).is_ok()
                                        && domain(u).is_none_or(|d| e.allowed.get(&sid).is_some_and(|a| a.contains(&d)));
                                    let request = p["requestId"].clone();
                                    if !allowed {
                                        automatic = Some(block(&mut e, &sid, u, &request, "Open this domain explicitly for approval; only http(s)/about:blank allowed"));
                                    } else if let Some(name) = lookup_name(u) {
                                        // Other events must not wait for the lookup.
                                        let (tx, state, sid, url) = (callback_tx.clone(), shared.clone(), sid.clone(), u.to_owned());
                                        tokio::spawn(async move {
                                            let (method, params) = match private_address(&name).await {
                                                Some(ip) => block(&mut state.lock().unwrap(), &sid, &url, &request,
                                                    &format!("{name} resolves to {ip}; loopback and private addresses are blocked. Open a page on this machine as http://localhost:PORT")),
                                                None => proceed(&request),
                                            };
                                            let (reply, rx) = oneshot::channel();
                                            if tx.send((method.into(), params, Some(sid), reply)).is_ok() { let _ = rx.await; }
                                        });
                                    } else {
                                        automatic = Some(proceed(&request));
                                    }
                                }
                                "Runtime.consoleAPICalled" => { if let Some(q) = e.console.get_mut(&sid) { push(q,p.clone()); } }
                                "Network.responseReceived" | "Network.loadingFailed" => { if let Some(q) = e.network.get_mut(&sid) { push(q,p.clone()); } }
                                _ => {}
                            }
                        }
                        if wake_waiters {
                            shared_notify.notify_waiters();
                        }
                        if let Some((method,params)) = automatic {
                            id += 1;
                            let msg = json!({"id":id,"method":method,"params":params,"sessionId":sid});
                            if sink.send(msg.to_string().into()).await.is_err() { break; }
                        }
                    }
                }
            }
            shared.lock().unwrap().closed = true;
            shared_notify.notify_waiters();
            for (_, reply) in pending {
                let _ = reply.send(Err("CDP connection closed".into()));
            }
        });
        Self { tx, task, events, notify }
    }
    pub async fn call(&self, session: Option<&str>, method: &str, params: Value) -> Result<Value> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send((method.into(), params, session.map(str::to_owned), tx))
            .map_err(|_| "CDP worker closed".to_owned())?;
        tokio::time::timeout(Duration::from_secs(7),rx).await.map_err(|_| format!("CDP timeout: {method}; execution may have happened, do not replay automatically"))?.map_err(|_| "CDP connection closed".to_owned())?
    }
    pub fn epoch(&self, sid: &str) -> u64 {
        *self.events.lock().unwrap().epochs.get(sid).unwrap_or(&0)
    }
}
impl Drop for Cdp {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::{tungstenite::protocol::Role, WebSocketStream};

    #[tokio::test]
    async fn fetch_enforces_domain_allowlist_and_ssrf_on_all_subresource_types() {
        let (client, server) = tokio::io::duplex(65536);
        let peer = tokio::spawn(async move {
            let mut wire = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
            let cases = [
                ("req-doc-ok", "Document", "https://allowed.test/"),
                ("req-img-evil", "Image", "https://evil.test/leak.png"),
                ("req-fetch-evil", "Fetch", "https://evil.test/api"),
                ("req-xhr-ssrf", "XHR", "http://169.254.169.254/latest/meta-data/"),
                ("req-script-ok", "Script", "https://allowed.test/app.js"),
                ("req-style-local", "Stylesheet", "http://127.0.0.1:8080/a.css"),
                ("req-dev-ok", "Document", "http://localhost:5173/"),
                ("req-dev-other-port", "Fetch", "http://localhost:8787/api"),
                ("req-name-private", "Document", "http://private.test/"),
            ];
            let mut decisions = HashMap::new();
            for (req_id, res_type, url) in cases {
                let ev = json!({
                    "method": "Fetch.requestPaused",
                    "sessionId": "sid-1",
                    "params": {
                        "requestId": req_id,
                        "resourceType": res_type,
                        "request": { "url": url }
                    }
                });
                wire.send(ev.to_string().into()).await.unwrap();
                let reply = wire.next().await.unwrap().unwrap();
                let v: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
                decisions.insert(
                    v["params"]["requestId"].as_str().unwrap().to_owned(),
                    v["method"].as_str().unwrap().to_owned(),
                );
            }
            decisions
        });

        let cdp = Cdp::with_socket(
            WebSocketStream::from_raw_socket(client, Role::Client, None).await,
            Default::default(),
            Default::default(),
        );
        cdp.events.lock().unwrap().allowed.insert(
            "sid-1".into(),
            ["allowed.test", "private.test", "localhost:5173"]
                .map(str::to_owned)
                .into(),
        );

        let decisions = tokio::time::timeout(Duration::from_secs(5), peer)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(decisions["req-doc-ok"], "Fetch.continueRequest");
        assert_eq!(decisions["req-script-ok"], "Fetch.continueRequest");
        assert_eq!(decisions["req-img-evil"], "Fetch.failRequest");
        assert_eq!(decisions["req-fetch-evil"], "Fetch.failRequest");
        assert_eq!(decisions["req-xhr-ssrf"], "Fetch.failRequest");
        assert_eq!(decisions["req-style-local"], "Fetch.failRequest");
        // This machine is approved by port, and a name is judged by where it leads.
        assert_eq!(decisions["req-dev-ok"], "Fetch.continueRequest");
        assert_eq!(decisions["req-dev-other-port"], "Fetch.failRequest");
        assert_eq!(decisions["req-name-private"], "Fetch.failRequest");
        let notices = json!(cdp.events.lock().unwrap().notices).to_string();
        assert!(
            notices.contains("private.test resolves to 10.0.0.5"),
            "{notices}"
        );
        drop(cdp);
    }

    #[tokio::test]
    async fn file_root_is_isolated_per_session_and_cleared_after_batch() {
        let ws = tempfile::tempdir().unwrap();
        let doc = ws.path().join("page.html");
        std::fs::write(&doc, "<h1>ok</h1>").unwrap();
        let file_url = url::Url::from_file_path(&doc).unwrap().to_string();

        let (client, server) = tokio::io::duplex(65536);
        let url_for_peer = file_url.clone();
        let (phase2_tx, phase2_rx) = oneshot::channel::<()>();
        let peer = tokio::spawn(async move {
            let mut wire = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
            let mut out = Vec::new();
            for (req_id, sid) in [("r-a-active", "sid-a"), ("r-b-other", "sid-b")] {
                let ev = json!({
                    "method": "Fetch.requestPaused",
                    "sessionId": sid,
                    "params": {
                        "requestId": req_id,
                        "resourceType": "Document",
                        "request": { "url": url_for_peer }
                    }
                });
                wire.send(ev.to_string().into()).await.unwrap();
                let reply = wire.next().await.unwrap().unwrap();
                let v: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
                out.push((
                    v["params"]["requestId"].as_str().unwrap().to_owned(),
                    v["method"].as_str().unwrap().to_owned(),
                ));
            }
            phase2_rx.await.unwrap();
            let ev = json!({
                "method": "Fetch.requestPaused",
                "sessionId": "sid-a",
                "params": {
                    "requestId": "r-a-after-clear",
                    "resourceType": "Document",
                    "request": { "url": url_for_peer }
                }
            });
            wire.send(ev.to_string().into()).await.unwrap();
            let reply = wire.next().await.unwrap().unwrap();
            let v: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
            out.push((
                v["params"]["requestId"].as_str().unwrap().to_owned(),
                v["method"].as_str().unwrap().to_owned(),
            ));
            out
        });

        let cdp = Cdp::with_socket(
            WebSocketStream::from_raw_socket(client, Role::Client, None).await,
            Default::default(),
            Default::default(),
        );
        cdp.events
            .lock()
            .unwrap()
            .roots
            .insert("sid-a".into(), std::fs::canonicalize(ws.path()).unwrap());

        // Wait until both phase-1 requests were answered (sid-b blocked adds a notice).
        tokio::time::timeout(Duration::from_secs(3), async {
            while cdp.events.lock().unwrap().notices.is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        // Simulate clearing sid-a's root after batch settlement.
        cdp.events.lock().unwrap().roots.remove("sid-a");
        let _ = phase2_tx.send(());

        let out = tokio::time::timeout(Duration::from_secs(5), peer)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out[0], ("r-a-active".into(), "Fetch.continueRequest".into()));
        assert_eq!(out[1], ("r-b-other".into(), "Fetch.failRequest".into()));
        assert_eq!(out[2], ("r-a-after-clear".into(), "Fetch.failRequest".into()));
        drop(cdp);
    }

    #[tokio::test]
    async fn attach_aborts_immediately_when_cdp_init_fails() {
        let (client, server) = tokio::io::duplex(65536);
        let peer = tokio::spawn(async move {
            let mut wire = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
            let attached = json!({
                "method": "Target.attachedToTarget",
                "params": {
                    "sessionId": "sid-fail",
                    "targetInfo": { "targetId": "t-fail", "type": "page" }
                }
            });
            wire.send(attached.to_string().into()).await.unwrap();
            while let Some(Ok(msg)) = wire.next().await {
                let rec: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                let resp = if rec["method"] == "Fetch.enable" {
                    json!({"id": rec["id"], "error": {"code": -32000, "message": "Fetch.enable denied"}})
                } else {
                    json!({"id": rec["id"], "result": {}})
                };
                wire.send(resp.to_string().into()).await.unwrap();
            }
        });

        let cdp = Cdp::with_socket(
            WebSocketStream::from_raw_socket(client, Role::Client, None).await,
            Default::default(),
            Default::default(),
        );
        let start = std::time::Instant::now();
        let err = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let notified = cdp.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some((_, _, AttachState::Failed(err))) =
                    cdp.events.lock().unwrap().attached.get("t-fail").cloned()
                {
                    return err;
                }
                notified.await;
            }
        })
        .await
        .expect("init failure must propagate promptly");
        assert!(err.contains("Fetch.enable denied"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(1));
        drop(cdp);
        peer.abort();
    }
}
