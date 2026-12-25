//! A subscription: what it asked for, how far it is, and how it begins.

use super::*;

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

/// A signed position in a fixed baseline cut; no per-client server cache.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineCheckpoint {
    pub(super) cut: u64,
    pub(super) after: u64,
    pub(super) next_part: u64,
    pub(super) window: Option<(u64, u64)>,
    pub(super) proof: String,
}

pub struct BaselineResume {
    pub checkpoint: Option<BaselineCheckpoint>,
}

/// What the client of a subscription understands beyond whole events and whole live blocks.
#[derive(Default)]
pub struct SubscribeOptions {
    /// A live block that grows is sent as its new end.
    pub live_deltas: bool,
    /// The baseline of a single session starts at its last turns; older ones are read as history.
    pub timeline_v1: bool,
    /// The stream parts of a finished message are joined in a baseline.
    pub compact_baseline: bool,
    /// The client can go on with a baseline that was cut off.
    pub baseline_resume: Option<BaselineResume>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Baseline,
    Resume,
    Tail,
}

pub(super) struct Pending {
    pub(super) cut: u64,
    pub(super) after: u64,
    pub(super) mode: Mode,
    pub(super) exact_page: bool,
    pub(super) window: Option<(u64, u64)>,
    pub(super) events_done: bool,
    pub(super) live: VecDeque<Arc<LiveFrame>>,
    pub(super) part: u64,
    pub(super) empty_baseline: bool,
    pub(super) continued_baseline: bool,
}

pub struct Subscription {
    pub(super) sessions: BTreeSet<String>,
    pub(super) global: bool,
    pub(super) manage: bool,
    pub key: String,
    pub through: u64,
    pub(super) live_deltas: bool,
    pub(super) timeline_v1: bool,
    pub(super) baseline_resumable: bool,
    /// 子会话视图：跳过不显示的类型，工具输出按需取 / Child view: skip unrendered types, defer tool content.
    pub(super) child_view: bool,
    pub(super) baseline_parts: Option<BaselineParts>,
    pub(super) live_bases: BTreeMap<String, LiveBase>,
    pub(super) pending: Option<Pending>,
    /// 回放期间复用的会话序号集合，追上后丢弃 / Session seqs reused while replaying, dropped once caught up.
    pub(super) note_seqs: Option<NoteSeqs>,
    pub metrics: ReplayMetrics,
}

pub struct Replay {
    pub acceptance: Value,
    pub notifications: Vec<Value>,
    pub subscription: Subscription,
}

/// 实际解码/读取计数与峰值预算，用于有界性回归 / Actual decode/read counts and peak budgets for boundedness regression.
#[derive(Default, Debug)]
pub struct ReplayMetrics {
    pub rows_read: u64,
    /// 各次查询 LIMIT 之和：语句要排序，选出多少行就投影多少行。远大于 rows_read 说明每页都在白扫。
    /// Sum of the LIMITs asked of the statement, which sorts and so projects every row it selects.
    /// Far above rows_read means each page scans rows it throws away.
    pub rows_requested: u64,
    pub decoded_bytes: u64,
    pub peak_page_bytes: usize,
    pub peak_batch_bytes: usize,
}

impl Subscription {
    pub fn replay_pending(&self) -> bool {
        self.pending.is_some()
    }
}

impl Dispatcher {
    pub fn begin(&self, device: &Device, request: Subscribe, options: SubscribeOptions) -> Result<Replay> {
        let SubscribeOptions { live_deltas, timeline_v1, compact_baseline, baseline_resume } = options;
        device.require(DeviceScope::Read)?;
        if request.session_ids.len() > 500 || request.session_ids.iter().any(|s| s.is_empty() || s == "global") {
            return Err(Error::invalid());
        }
        let sessions: BTreeSet<String> = request.session_ids.into_iter().collect();
        let key = blake3::hash(
            serde_json::to_string(&json!([
                sessions,
                request.include_global,
                [1, (if timeline_v1 { 1 } else { 0 }) | (if compact_baseline { 2 } else { 0 })],
                device.id,
                device.auth_revision
            ]))?
            .as_bytes(),
        )
        .to_hex()
        .to_string();
        let baseline_resumable = baseline_resume.is_some();
        let continuation = baseline_resume.and_then(|resume| resume.checkpoint);
        let mut subscription = Subscription {
            sessions,
            global: request.include_global,
            manage: device.scopes.contains(&DeviceScope::Manage),
            key: key.clone(),
            through: 0,
            live_deltas,
            timeline_v1,
            baseline_resumable,
            child_view: false,
            baseline_parts: (compact_baseline && request.mode == "baseline").then(BaselineParts::default),
            live_bases: BTreeMap::new(),
            pending: None,
            note_seqs: None,
            metrics: ReplayMetrics::default(),
        };
        // A new subscription always takes a fresh durable cut (outside Dispatcher::state lock).
        let (h, floor) = self.cut(true)?;
        // 先验证切点/游标，验证通过前不读取任何事件正文 / Validate cut/cursor before reading any event bodies.
        let (mode, after) = match request.mode.as_str() {
            "baseline" => {
                if request.cursor.is_some() {
                    return Err(Error::invalid());
                }
                let after = if let Some(cp) = &continuation {
                    let proof = blake3::Hash::from_hex(&cp.proof).map_err(|_| Error::invalid())?;
                    if self.sign_baseline(&key, cp) != proof || cp.cut > h {
                        return Err(Error::rpc(-32011, "RESET_REQUIRED"));
                    }
                    if cp.after < floor.saturating_sub(1) {
                        return Err(Error::rpc(-32012, "CURSOR_EXPIRED"));
                    }
                    cp.after
                } else {
                    0
                };
                (Mode::Baseline, after)
            }
            "resume" => {
                if continuation.is_some() {
                    return Err(Error::invalid());
                }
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
                (Mode::Resume, n)
            }
            _ => return Err(Error::invalid()),
        };
        let window = if let Some(cp) = &continuation {
            cp.window
        } else if timeline_v1 && mode == Mode::Baseline && subscription.sessions.len() == 1 {
            let session = subscription.sessions.first().expect("one session");
            self.store.read_with(|c| part_packing::recent_window(c, session, h, true, RECENT_TURNS))?
        } else {
            None
        };
        subscription.through = after;
        // Retain the durable cut, but refresh ephemeral live snapshots on a new socket.
        let live = {
            let state = self.state.lock().expect("dispatcher");
            Self::freeze_live(&state, &subscription, false)?
        };
        let cut = continuation.as_ref().map_or(h, |cp| cp.cut);
        subscription.pending = Some(Pending {
            cut,
            after,
            mode,
            exact_page: false,
            window,
            events_done: after == cut,
            live,
            part: continuation.as_ref().map_or(0, |cp| cp.next_part),
            empty_baseline: mode == Mode::Baseline,
            continued_baseline: continuation.is_some(),
        });
        let notifications = self.advance(&mut subscription)?;
        Ok(Replay {
            acceptance: json!({"subscription_key":key,"mode":request.mode,"cut_gseq":cut.to_string()}),
            notifications,
            subscription,
        })
    }

    pub(super) fn sign_baseline(&self, subscription_key: &str, cp: &BaselineCheckpoint) -> blake3::Hash {
        let data = json!([subscription_key, cp.cut, cp.after, cp.next_part, cp.window]).to_string();
        blake3::keyed_hash(&self.baseline_signing_key, data.as_bytes())
    }
}
