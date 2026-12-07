//! Bounded CDP transport. One reader task handles unsolicited events even while idle.
use super::{domain, valid_url_in, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};

#[derive(Default)]
pub struct Events {
    pub epochs: HashMap<String, u64>,
    pub attached: HashMap<String, (String, String, bool)>, // target -> (session, opener, ready)
    pub allowed: HashMap<String, HashSet<String>>,
    pub root: Option<std::path::PathBuf>,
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
impl Cdp {
    pub async fn connect(endpoint: &str, known_domains: HashMap<String,HashSet<String>>, root: Option<std::path::PathBuf>) -> Result<Self> {
        let (socket, _) = tokio_tungstenite::connect_async(endpoint)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Self::with_socket(socket, known_domains, root))
    }
    pub(super) fn with_socket<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static>(
        socket: tokio_tungstenite::WebSocketStream<S>,
        mut known_domains: HashMap<String,HashSet<String>>,
        root: Option<std::path::PathBuf>,
    ) -> Self {
        let (mut sink, mut stream) = socket.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<(
            String,
            Value,
            Option<String>,
            oneshot::Sender<Result<Value>>,
        )>();
        let events = Arc::new(Mutex::new(Events {root,..Default::default()}));
        let shared = events.clone();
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
                                e.attached.insert(target.clone(),(session.clone(),opener,false));
                            }
                            let tx=callback_tx.clone();let state=shared.clone();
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
                                let ready=tokio::time::timeout(Duration::from_secs(5),init).await.is_ok_and(|r|r.is_ok());
                                if let Some(entry)=state.lock().unwrap().attached.get_mut(&target){entry.2=ready;}
                            });
                            continue;
                        }
                        let mut automatic = None;
                        {
                            let mut e = shared.lock().expect("CDP events");
                            match method {
                                "Target.detachedFromTarget" => {
                                    if let Some(s)=p["sessionId"].as_str(){e.allowed.remove(s);e.epochs.remove(s);e.console.remove(s);e.network.remove(s);e.attached.retain(|_,(session,_,_)|session!=s);}
                                }
                                "Page.frameNavigated" if p["frame"].get("parentId").is_none() => { *e.epochs.entry(sid.clone()).or_default() += 1; }
                                "Page.navigatedWithinDocument" => { *e.epochs.entry(sid.clone()).or_default() += 1; }
                                "Page.javascriptDialogOpening" => {
                                    push(&mut e.notices, json!({"session":sid,"dialog":p,"handled":"dismissed"}));
                                    automatic = Some(("Page.handleJavaScriptDialog", json!({"accept":false})));
                                }
                                "Fetch.requestPaused" => {
                                    let u = p["request"]["url"].as_str().unwrap_or("");
                                    let allowed = valid_url_in(u, e.root.as_deref()).is_ok() && (p["resourceType"] != "Document" || domain(u).is_none_or(|d| e.allowed.get(&sid).is_some_and(|a| a.contains(&d))));
                                    automatic = Some(if allowed { ("Fetch.continueRequest",json!({"requestId":p["requestId"]})) }
                                        else { push(&mut e.notices,json!({"session":sid,"blocked_url":u,"reason":"Open this domain explicitly for approval; only http(s)/about:blank allowed"})); ("Fetch.failRequest",json!({"requestId":p["requestId"],"errorReason":"BlockedByClient"})) });
                                }
                                "Runtime.consoleAPICalled" => { if let Some(q) = e.console.get_mut(&sid) { push(q,p.clone()); } }
                                "Network.responseReceived" | "Network.loadingFailed" => { if let Some(q) = e.network.get_mut(&sid) { push(q,p.clone()); } }
                                _ => {}
                            }
                        }
                        if let Some((method,params)) = automatic {
                            id += 1;
                            let msg = json!({"id":id,"method":method,"params":params,"sessionId":sid});
                            if sink.send(msg.to_string().into()).await.is_err() { break; }
                        }
                    }
                }
            }
            for (_, reply) in pending {
                let _ = reply.send(Err("CDP connection closed".into()));
            }
        });
        Self { tx, task, events }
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
