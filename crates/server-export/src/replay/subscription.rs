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
    /// The view of a subagent: event types that it does not draw are left out, tool output is read on demand.
    pub(super) child_view: bool,
    pub(super) baseline_parts: Option<BaselineParts>,
    pub(super) live_bases: BTreeMap<String, LiveBase>,
    pub(super) pending: Option<Pending>,
    /// Read once per replay, and dropped when it has caught up.
    pub(super) note_seqs: Option<NoteSeqs>,
    pub metrics: ReplayMetrics,
}

pub struct Replay {
    pub acceptance: Value,
    pub notifications: Vec<Value>,
    pub subscription: Subscription,
}

/// What a subscription has read and sent, for the tests that prove its limits.
#[derive(Default, Debug)]
pub struct ReplayMetrics {
    pub rows_read: u64,
    /// The sum of the limits of all statements. A statement builds every row that it selects, so a number far above
    /// `rows_read` means that the pages build rows and throw them away.
    pub rows_requested: u64,
    pub decoded_bytes: u64,
    pub peak_page_bytes: usize,
    pub peak_batch_bytes: usize,
}

impl Subscription {
    /// Follows `sessions` and nothing else, with whole events and whole live blocks.
    pub(super) fn new(sessions: BTreeSet<String>, key: String) -> Self {
        Self {
            sessions,
            global: false,
            manage: false,
            key,
            through: 0,
            live_deltas: false,
            timeline_v1: false,
            baseline_resumable: false,
            child_view: false,
            baseline_parts: None,
            live_bases: BTreeMap::new(),
            pending: None,
            note_seqs: None,
            metrics: ReplayMetrics::default(),
        }
    }

    pub fn replay_pending(&self) -> bool {
        self.pending.is_some()
    }
}

impl Pending {
    /// The events after `after`, up to the cut.
    pub(super) fn new(mode: Mode, after: u64, cut: u64) -> Self {
        Self {
            cut,
            after,
            mode,
            exact_page: false,
            window: None,
            events_done: after >= cut,
            live: VecDeque::new(),
            part: 0,
            empty_baseline: false,
            continued_baseline: false,
        }
    }
}

/// Names what a subscription asked for. A cursor is only good for the same subscription of the same device.
fn subscription_key(
    device: &Device,
    sessions: &BTreeSet<String>,
    global: bool,
    options: &SubscribeOptions,
) -> Result<String> {
    let form = u8::from(options.timeline_v1) | u8::from(options.compact_baseline) << 1;
    let parts = json!([sessions, global, [1, form], device.id, device.auth_revision]);
    Ok(blake3::hash(serde_json::to_string(&parts)?.as_bytes()).to_hex().to_string())
}

impl Dispatcher {
    pub fn begin(&self, device: &Device, request: Subscribe, options: SubscribeOptions) -> Result<Replay> {
        device.require(DeviceScope::Read)?;
        if request.session_ids.len() > 500 || request.session_ids.iter().any(|s| s.is_empty() || s == "global") {
            return Err(Error::invalid());
        }
        let sessions: BTreeSet<String> = request.session_ids.into_iter().collect();
        let key = subscription_key(device, &sessions, request.include_global, &options)?;
        let mut subscription = Subscription {
            global: request.include_global,
            manage: device.scopes.contains(&DeviceScope::Manage),
            live_deltas: options.live_deltas,
            timeline_v1: options.timeline_v1,
            baseline_resumable: options.baseline_resume.is_some(),
            baseline_parts: (options.compact_baseline && request.mode == "baseline").then(BaselineParts::default),
            ..Subscription::new(sessions, key.clone())
        };
        let checkpoint = options.baseline_resume.and_then(|resume| resume.checkpoint);
        // Check the position before any event is read, against a cut of its own.
        let (head, floor) = self.cut(true)?;
        let (mode, after) = match (request.mode.as_str(), request.cursor, &checkpoint) {
            ("baseline", None, None) => (Mode::Baseline, 0),
            ("baseline", None, Some(checkpoint)) => {
                (Mode::Baseline, self.position_of_checkpoint(&key, checkpoint, head, floor)?)
            }
            ("resume", Some(cursor), None) => (Mode::Resume, self.position_of_cursor(&key, &cursor, head, floor)?),
            _ => return Err(Error::invalid()),
        };
        subscription.through = after;
        let mut pending = Pending::new(mode, after, checkpoint.as_ref().map_or(head, |checkpoint| checkpoint.cut));
        pending.empty_baseline = mode == Mode::Baseline;
        if let Some(checkpoint) = &checkpoint {
            pending.window = checkpoint.window;
            pending.part = checkpoint.next_part;
            pending.continued_baseline = true;
        } else if options.timeline_v1 && mode == Mode::Baseline && subscription.sessions.len() == 1 {
            let session = subscription.sessions.first().expect("one session");
            pending.window =
                self.store.read_with(|c| part_packing::recent_window(c, session, head, true, RECENT_TURNS))?;
        }
        // The cut of a checkpoint stays, but a new connection starts with the live blocks of now.
        pending.live = Self::freeze_live(&self.state.lock().expect("dispatcher"), &subscription, false)?;
        let cut = pending.cut;
        subscription.pending = Some(pending);
        let notifications = self.advance(&mut subscription)?;
        Ok(Replay {
            acceptance: json!({"subscription_key":key,"mode":request.mode,"cut_gseq":cut.to_string()}),
            notifications,
            subscription,
        })
    }

    fn position_of_cursor(&self, key: &str, cursor: &Cursor, head: u64, floor: u64) -> Result<u64> {
        if cursor.subscription_key != key || cursor.log_epoch != self.log_epoch {
            return Err(Error::rpc(-32011, "RESET_REQUIRED"));
        }
        let after = decimal(&cursor.gseq)?;
        if after > head {
            return Err(Error::rpc(-32013, "CURSOR_AHEAD"));
        }
        if after < floor.saturating_sub(1) {
            return Err(Error::rpc(-32012, "CURSOR_EXPIRED"));
        }
        Ok(after)
    }

    fn position_of_checkpoint(&self, key: &str, checkpoint: &BaselineCheckpoint, head: u64, floor: u64) -> Result<u64> {
        let proof = blake3::Hash::from_hex(&checkpoint.proof).map_err(|_| Error::invalid())?;
        if self.sign_baseline(key, checkpoint) != proof || checkpoint.cut > head {
            return Err(Error::rpc(-32011, "RESET_REQUIRED"));
        }
        if checkpoint.after < floor.saturating_sub(1) {
            return Err(Error::rpc(-32012, "CURSOR_EXPIRED"));
        }
        Ok(checkpoint.after)
    }

    /// The position after the chunk that is about to be sent. The client sends it back as it is: a string, because a
    /// number in JavaScript cannot hold every event number.
    pub(super) fn checkpoint(&self, key: &str, pending: &Pending) -> Result<String> {
        let mut checkpoint = BaselineCheckpoint {
            cut: pending.cut,
            after: pending.after,
            next_part: pending.part + 1,
            window: pending.window,
            proof: String::new(),
        };
        checkpoint.proof = self.sign_baseline(key, &checkpoint).to_hex().to_string();
        Ok(serde_json::to_string(&checkpoint)?)
    }

    fn sign_baseline(&self, key: &str, cp: &BaselineCheckpoint) -> blake3::Hash {
        let data = json!([key, cp.cut, cp.after, cp.next_part, cp.window]).to_string();
        blake3::keyed_hash(&self.baseline_signing_key, data.as_bytes())
    }
}
