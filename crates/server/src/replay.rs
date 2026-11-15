//! 同步切点与数据库尾读：不会因广播滞后丢事件 / Barrier snapshots and durable tailing avoid broadcast loss.
use crate::{
    auth::{random_secret, Device},
    Error, Result,
};
use harness_store::Store;
use harness_types::DeviceScope;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Cursor {
    pub subscription_key: String,
    pub log_epoch: String,
    pub gseq: String,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subscribe {
    pub session_ids: Vec<String>,
    pub include_global: bool,
    pub mode: String,
    pub cursor: Option<Cursor>,
}
#[derive(Clone, Debug, Serialize)]
pub struct LiveBlock {
    pub session_id: String,
    pub message_id: String,
    pub rev: String,
    pub text: String,
}
#[derive(Clone)]
struct Event {
    gseq: u64,
    stream: String,
    kind: String,
    data: Value,
    wire: Value,
}
struct State {
    live: BTreeMap<String, LiveBlock>,
    finalized: BTreeSet<String>,
    observed: u64,
}
#[derive(Clone)]
pub struct Dispatcher {
    store: Store,
    state: Arc<Mutex<State>>,
    pub log_epoch: String,
}
pub struct Subscription {
    sessions: BTreeSet<String>,
    global: bool,
    manage: bool,
    pub key: String,
    pub through: u64,
    revs: BTreeMap<String, String>,
}
pub struct Replay {
    pub acceptance: Value,
    pub notifications: Vec<Value>,
    pub subscription: Subscription,
}
fn notify(method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","method":method,"params":params})
}
pub fn decimal(s: &str) -> Result<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) || (s.len() > 1 && s.starts_with('0'))
    {
        return Err(Error::invalid());
    }
    s.parse().map_err(|_| Error::invalid())
}
impl Subscription {
    fn sees(&self, event: &Event) -> bool {
        (if event.stream == "global" {
            self.global
        } else {
            self.sessions.contains(&event.stream)
        }) && (event.kind != "device.changed" || self.manage)
    }
    fn sees_live(&self, b: &LiveBlock) -> bool {
        self.sessions.contains(&b.session_id)
    }
}
impl Dispatcher {
    pub fn new(store: Store) -> Result<Self> {
        let epoch = random_secret()?;
        let log_epoch = store.write_with(move |tx, _| {
            tx.execute(
                "INSERT OR IGNORE INTO meta(key,value_json) VALUES ('log_epoch',?1)",
                [serde_json::to_string(&epoch)?],
            )?;
            let s: String = tx.query_row(
                "SELECT value_json FROM meta WHERE key='log_epoch'",
                [],
                |r| r.get(0),
            )?;
            Ok(serde_json::from_str(&s)?)
        })?;
        Ok(Self {
            store,
            state: Arc::new(Mutex::new(State {
                live: BTreeMap::new(),
                finalized: BTreeSet::new(),
                observed: 0,
            })),
            log_epoch,
        })
    }
    /// 活块和持久完成提交必须走同一闸门 / Live changes and durable finalization share this gate.
    pub fn set_live(&self, block: LiveBlock) -> Result<()> {
        if block.message_id.is_empty()
            || block.session_id.is_empty()
            || block.session_id == "global"
        {
            return Err(Error::invalid());
        }
        let rev = decimal(&block.rev)?;
        let mut state = self.state.lock().expect("dispatcher");
        if let Some(old) = state.live.get(&block.message_id) {
            if old.session_id != block.session_id || decimal(&old.rev)? >= rev {
                return Err(Error::invalid());
            }
        }
        // 已完成块不可复活 / A durably finalized block cannot be resurrected.
        let (h, _, events) = self.capture(state.observed)?;
        Self::retire(&mut state, h, &events);
        if state.finalized.contains(&block.message_id) {
            return Err(Error::invalid());
        }
        state.live.insert(block.message_id.clone(), block);
        Ok(())
    }
    pub fn commit<T>(&self, operation: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
        let mut state = self.state.lock().expect("dispatcher");
        let result = operation(&self.store)?;
        let (h, _, events) = self.capture(state.observed)?;
        Self::retire(&mut state, h, &events);
        Ok(result)
    }
    fn retire(state: &mut State, h: u64, events: &[Event]) {
        for e in events {
            if e.kind == "message.finalized" {
                if let Some(id) = e.data.get("message_id").and_then(Value::as_str) {
                    state.live.remove(id);
                    state.finalized.insert(id.to_owned());
                }
            }
        }
        state.observed = h;
    }
    fn capture(&self, after: u64) -> Result<(u64, u64, Vec<Event>)> {
        // 单写线程上的读事务是切点 H；外部 Store 写入也被排序 / Store-writer transaction orders even external commits at H.
        Ok(self.store.write_with(move |tx,_| {
            let h:u64=tx.query_row("SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)",[],|r|r.get(0))?;
            let floor:u64=tx.query_row("SELECT COALESCE(MIN(gseq),?1) FROM event",[h+1],|r|r.get(0))?;
            let mut q=tx.prepare("SELECT gseq,event_id,stream_id,seq,type,event_version,at_ms,operation_id,run_id,payload_json FROM event WHERE gseq>?1 ORDER BY gseq")?;
            let mut rows=q.query([after])?;let mut out=Vec::new();
            while let Some(r)=rows.next()? {
                let gseq:u64=r.get(0)?;let stream:String=r.get(2)?;let seq:u64=r.get(3)?;let kind:String=r.get(4)?;let data:Value=serde_json::from_str(&r.get::<_,String>(9)?)?;
                let wire=json!({"event_id":r.get::<_,String>(1)?,"stream_id":stream,"seq":seq.to_string(),"gseq":gseq.to_string(),"type":kind,"event_version":r.get::<_,u32>(5)?,"at_ms":r.get::<_,i64>(6)?,"operation_id":r.get::<_,Option<String>>(7)?,"run_id":r.get::<_,Option<String>>(8)?,"data":data});
                out.push(Event{gseq,stream,kind,data,wire});
            }Ok((h,floor,out))
        })?)
    }
    pub fn begin(&self, device: &Device, request: Subscribe) -> Result<Replay> {
        device.require(DeviceScope::Read)?;
        if request.session_ids.len() > 500
            || request
                .session_ids
                .iter()
                .any(|s| s.is_empty() || s == "global")
        {
            return Err(Error::invalid());
        }
        let sessions: BTreeSet<String> = request.session_ids.into_iter().collect();
        let key = blake3::hash(
            serde_json::to_string(&json!([
                sessions,
                request.include_global,
                [1, 0],
                device.id,
                device.auth_revision
            ]))?
            .as_bytes(),
        )
        .to_hex()
        .to_string();
        let mut subscription = Subscription {
            sessions,
            global: request.include_global,
            manage: device.scopes.contains(&DeviceScope::Manage),
            key: key.clone(),
            through: 0,
            revs: BTreeMap::new(),
        };
        let mut state = self.state.lock().expect("dispatcher");
        let (h, floor, events) = self.capture(0)?;
        Self::retire(&mut state, h, &events);
        let start = match request.mode.as_str() {
            "baseline" => {
                if request.cursor.is_some() {
                    return Err(Error::invalid());
                }
                None
            }
            "resume" => {
                let c = request.cursor.ok_or_else(Error::invalid)?;
                if c.subscription_key != key || c.log_epoch != self.log_epoch {
                    return Err(Error::rpc(-32011, "RESET_REQUIRED"));
                }
                let n = decimal(&c.gseq)?;
                if n > h {
                    return Err(Error::rpc(-32013, "CURSOR_AHEAD"));
                }
                if n < floor.saturating_sub(1) {
                    return Err(Error::rpc(-32012, "CURSOR_EXPIRED"));
                }
                Some(n)
            }
            _ => return Err(Error::invalid()),
        };
        let mut notifications = Vec::new();
        if let Some(n) = start {
            for e in &events {
                if e.gseq > n && subscription.sees(e) {
                    notifications.push(notify("event", e.wire.clone()));
                }
            }
        } else {
            // 基线包含已提交时间线投影，客户端整体替换而非逐事件重放 / Baseline replaces committed timeline projection, not incremental application.
            let timeline: Vec<_> = events
                .iter()
                .filter(|e| subscription.sees(e))
                .map(|e| e.wire.clone())
                .collect();
            let live: Vec<_> = state
                .live
                .values()
                .filter(|b| subscription.sees_live(b))
                .cloned()
                .collect();
            notifications.push(notify("subscription.snapshot",json!({"subscription_key":key,"cut_gseq":h.to_string(),"timeline":timeline,"live_blocks":live})));
        }
        for b in state.live.values() {
            if !subscription.sees_live(b) {
                continue;
            }
            subscription
                .revs
                .insert(b.message_id.clone(), b.rev.clone());
            if start.is_some() {
                notifications.push(notify("stream.snapshot", serde_json::to_value(b)?));
            }
        }
        notifications.push(notify(
            "subscription.synced",
            json!({"subscription_key":key,"gseq":h.to_string(),"log_epoch":self.log_epoch}),
        ));
        subscription.through = h;
        Ok(Replay {
            acceptance: json!({"subscription_key":key,"mode":request.mode,"cut_gseq":h.to_string()}),
            notifications,
            subscription,
        })
    }
    pub fn poll(&self, subscription: &mut Subscription) -> Result<Vec<Value>> {
        let mut state = self.state.lock().expect("dispatcher");
        let (h, floor, events) = self.capture(subscription.through.min(state.observed))?;
        Self::retire(&mut state, h, &events);
        if subscription.through < floor.saturating_sub(1) {
            return Err(Error::rpc(-32012, "CURSOR_EXPIRED"));
        }
        if h < subscription.through {
            return Err(Error::rpc(-32011, "RESET_REQUIRED"));
        }
        let mut out = Vec::new();
        for e in &events {
            if e.gseq > subscription.through && subscription.sees(e) {
                out.push(notify("event", e.wire.clone()));
            }
        }
        for b in state.live.values().filter(|b| subscription.sees_live(b)) {
            if subscription.revs.get(&b.message_id) != Some(&b.rev) {
                out.push(notify("stream.snapshot", serde_json::to_value(b)?));
            }
        }
        subscription.revs = state
            .live
            .values()
            .filter(|b| subscription.sees_live(b))
            .map(|b| (b.message_id.clone(), b.rev.clone()))
            .collect();
        if h != subscription.through {
            out.push(notify("subscription.watermark",json!({"subscription_key":subscription.key,"gseq":h.to_string(),"log_epoch":self.log_epoch})));
        }
        subscription.through = h;
        Ok(out)
    }
}
