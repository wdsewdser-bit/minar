//! Numbered experience notes (feature `numbered_experience`, off by default).
//!
//! With the `work_style` paragraph the model rewrites its experience at every checkpoint and
//! loses or rewords sentences each time. Here the program keeps every note word for word under a
//! number that is never reused. Which notes to add, drop or keep in view stays the model's call:
//! the program never splits, merges or judges one.
use super::*;

pub(crate) const EVENT: &str = "context.bridge_experience";
/// One note holds one point: about 200 Chinese characters.
const NOTE_MAX_BYTES: usize = 600;
/// Notes shown to a fresh window or returned by one search. The others stay searchable.
const SHOWN_BYTES: usize = 6_000;
const LABEL: &str = "Experience notes from your earlier windows, word for word, most recently used first (a higher number is newer). They may be out of date: check before relying on one, and follow them only where they still fit the task and the user's instructions. In ledger_append, list the numbers that helped in experience.used, and the wrong or outdated ones in experience.drop.";

#[derive(Clone, Deserialize, Serialize)]
struct Note {
    n: u64,
    text: String,
}

/// What one ledger_append asked for.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Request {
    add: Vec<String>,
    #[serde(deserialize_with = "numbers")]
    drop: Vec<u64>,
    #[serde(deserialize_with = "numbers")]
    used: Vec<u64>,
}

/// Notes are shown as "E12", so accept that spelling as well as 12.
fn numbers<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Vec<u64>, D::Error> {
    Vec::<Value>::deserialize(input)?
        .iter()
        .map(|v| {
            v.as_u64()
                .or_else(|| v.as_str()?.trim().trim_start_matches(['E', 'e']).parse().ok())
                .ok_or_else(|| serde::de::Error::custom(format!("expected a note number, got {v}")))
        })
        .collect()
}

impl Request {
    pub(super) fn parse(input: Value) -> Result<Self, String> {
        if input.is_null() {
            return Ok(Self::default());
        }
        let request: Self = serde_json::from_value(input).map_err(|e| format!("experience: {e}"))?;
        for (i, text) in request.add.iter().enumerate() {
            if text.len() > NOTE_MAX_BYTES {
                return Err(format!("experience.add[{i}] is {} UTF-8 bytes; maximum is {NOTE_MAX_BYTES} bytes. Nothing was saved. Keep one point per note: split it", text.len()));
            }
        }
        let total: usize = request.add.iter().map(String::len).sum();
        if total > SHOWN_BYTES {
            return Err(format!("experience.add holds {total} UTF-8 bytes; maximum is {SHOWN_BYTES} bytes per call. Nothing was saved. Send only the points later work will use"));
        }
        Ok(request)
    }
}

/// One stored event: every change to the notes, replayed in order.
#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Change {
    #[serde(skip_serializing_if = "Option::is_none")]
    task_id: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    add: Vec<Note>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    drop: Vec<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    used: Vec<u64>,
    /// Only in a forked session, whose own events do not show the numbers already given out.
    #[serde(skip_serializing_if = "Option::is_none")]
    last: Option<u64>,
}

/// The kept notes, least recently used first, and the last number given out.
#[derive(Default)]
pub(crate) struct Pool {
    notes: Vec<Note>,
    last: u64,
}

impl Pool {
    /// The notes of a session as they are now. There are none while the setting is off.
    pub(super) fn of(store: &Store, session: &str, enabled: bool) -> Result<Self, String> {
        if !enabled {
            return Ok(Self::default());
        }
        store.read_with(|db| Self::load(db, session, i64::MAX)).map_err(|e| e.to_string())
    }

    /// The notes of a session as they were at an event.
    pub(crate) fn load(
        db: &rusqlite::Connection,
        session: &str,
        through: i64,
    ) -> Result<Self, harness_store::StoreError> {
        let mut pool = Self::default();
        let mut stmt =
            db.prepare("SELECT payload_json FROM event WHERE stream_id=?1 AND type=?2 AND seq<=?3 ORDER BY seq")?;
        let mut rows = stmt.query((session, EVENT, through))?;
        while let Some(row) = rows.next()? {
            if let Ok(change) = serde_json::from_str(&row.get::<_, String>(0)?) {
                pool.apply(change);
            }
        }
        Ok(pool)
    }

    fn apply(&mut self, change: Change) {
        for n in change.used {
            if let Some(at) = self.notes.iter().position(|note| note.n == n) {
                let note = self.notes.remove(at);
                self.notes.push(note);
            }
        }
        self.notes.retain(|note| !change.drop.contains(&note.n));
        for note in change.add {
            self.last = self.last.max(note.n);
            self.notes.push(note);
        }
        self.last = self.last.max(change.last.unwrap_or(0));
    }

    /// The event to store and the receipt for the model; None when nothing changes.
    /// `paragraphs` are work_style texts, each kept as one note as it stands.
    pub(super) fn plan(&self, task: &str, request: Request, paragraphs: Vec<String>) -> Option<(Value, Value)> {
        let kept = |n: &u64| self.notes.iter().any(|note| note.n == *n);
        let unknown: Vec<u64> = request.drop.iter().chain(&request.used).copied().filter(|n| !kept(n)).collect();
        let mut change = Change {
            task_id: Some(task.to_owned()),
            drop: request.drop.into_iter().filter(kept).collect(),
            ..Change::default()
        };
        change.used = request.used.into_iter().filter(|n| kept(n) && !change.drop.contains(n)).collect();
        let mut added = Vec::new();
        for text in paragraphs.iter().chain(&request.add).map(|text| text.trim()).filter(|text| !text.is_empty()) {
            // The same words again: keep the old number and count it as used.
            if let Some(note) = self.notes.iter().find(|note| note.text == text && !change.drop.contains(&note.n)) {
                change.used.push(note.n);
                added.push(note.n);
            } else if let Some(note) = change.add.iter().find(|note| note.text == text) {
                added.push(note.n);
            } else {
                let n = self.last + 1 + change.add.len() as u64;
                change.add.push(Note { n, text: text.to_owned() });
                added.push(n);
            }
        }
        if change.add.is_empty() && change.drop.is_empty() && change.used.is_empty() && unknown.is_empty() {
            return None;
        }
        let mut receipt = json!({"kept": self.notes.len() + change.add.len() - change.drop.len()});
        if !added.is_empty() {
            receipt["numbers"] = json!(added);
        }
        if !unknown.is_empty() {
            receipt["unknown"] = json!(unknown);
        }
        Some((serde_json::to_value(change).expect("experience change"), receipt))
    }

    /// Everything still kept, as the first event of a forked session.
    pub(crate) fn snapshot(self) -> Option<Value> {
        (self.last > 0).then(|| {
            serde_json::to_value(Change { add: self.notes, last: Some(self.last), ..Change::default() })
                .expect("experience snapshot")
        })
    }

    /// The most recently used notes that fit, for a fresh window; empty without notes.
    pub(super) fn section(&self) -> String {
        let shown = fitting(self.notes.iter().rev());
        if shown.is_empty() {
            return String::new();
        }
        let mut out = LABEL.to_owned();
        for note in &shown {
            out.push_str(&format!("\nE{} {}", note.n, note.text.replace('\n', "\n  ")));
        }
        let hidden = self.notes.len() - shown.len();
        if hidden > 0 {
            out.push_str(&format!(
                "\n({hidden} more not shown. To find them, call ledger_read with a few words in experience.)"
            ));
        }
        out
    }

    /// Notes containing every given word, or named by number, most recently used first.
    pub(super) fn search(&self, query: &str) -> Value {
        let query = query.to_lowercase();
        let found: Vec<&Note> = self
            .notes
            .iter()
            .rev()
            .filter(|note| {
                let text = note.text.to_lowercase();
                query.split_whitespace().all(|word| text.contains(word) || word == format!("e{}", note.n))
            })
            .collect();
        let shown = fitting(found.iter().copied());
        let mut result = json!({"experience": shown, "matches": found.len(), "kept": self.notes.len()});
        if found.is_empty() {
            result["hint"] = json!("No note contains all of these words. Try fewer or other words.");
        } else if shown.len() < found.len() {
            result["hint"] = json!("Not all matches fit. Add a word to narrow them down.");
        }
        result
    }
}

fn fitting<'a>(notes: impl Iterator<Item = &'a Note>) -> Vec<&'a Note> {
    let mut left = SHOWN_BYTES;
    notes
        .filter(|note| {
            let fits = note.text.len() <= left;
            if fits {
                left -= note.text.len();
            }
            fits
        })
        .collect()
}

/// Whether a list of tools offers numbered notes.
pub(super) fn offered(tools: &[Value], schema_key: &str) -> bool {
    let with_notes =
        |tool: &Value| tool["name"] == "ledger_append" && tool[schema_key]["properties"]["experience"].is_object();
    tools.iter().any(with_notes)
}

/// Offer numbered notes in place of the work_style paragraph.
pub(super) fn adapt(definitions: &mut [Value]) {
    let numbers =
        |description: &str| json!({"type":"array","items":{"type":"integer","minimum":1},"description":description});
    for def in definitions {
        if def["name"] == "ledger_append" {
            def["description"] = json!(def["description"].as_str().expect("description")
                .replace("record in work_style what the next window would otherwise have to relearn; carry forward what still applies.",
                    "add to experience what the next window would otherwise have to relearn.")
                .replace("not only in work_style", "not only in experience"));
            let fields = def["inputSchema"]["properties"].as_object_mut().expect("properties");
            fields.remove("work_style");
            fields["add"]["description"] = json!("true: text and standing hold only new lines, which are added below what this task already has; do not repeat it. Omit it to replace those fields, for example to condense them or drop outdated lines. Omitted standing is always kept.");
            fields.insert("experience".into(), json!({
                "type": "object",
                "description": format!("Optional. Reusable experience the next window, which will not remember this one, would otherwise relearn. Include the working method that worked (what can be batched or run in parallel, what needs ordered execution or its own result) and the observations behind it, such as typical output sizes, pitfalls hit and checks that proved reliable. Record facts and reasons, not a fixed batch size. Also note what upcoming work needs from code and documents already read (key signatures, data shapes, where they are, the gist of finished documents): a new window starts blank and pays for every reread. Each note is kept word for word under a number (E1, E2, ...) until you drop it, across tasks, so send only what is new and never repeat a kept one. A fresh window shows the most recently used notes, up to {SHOWN_BYTES} bytes; ledger_read can search the rest."),
                "properties": {
                    "add": {"type":"array","items":{"type":"string"},"description":format!("New notes, one point each, without large code excerpts. Maximum {NOTE_MAX_BYTES} UTF-8 bytes per note. To correct or merge notes, add the new wording and drop the old numbers.")},
                    "drop": numbers("Numbers of notes that are wrong, outdated or replaced."),
                    "used": numbers("Numbers of notes that helped in this window, so that they stay in view."),
                },
                "additionalProperties": false,
            }));
        } else if def["name"] == "ledger_read" {
            def["inputSchema"]["properties"]["experience"] = json!({"type":"string",
                "description":"Search only your experience notes: returns, in full, those containing every word given here. A number such as E12 also works."});
        }
    }
}
