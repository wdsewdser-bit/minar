//! The blocks of answers that are still being written, and what a subscriber has of them.

use super::*;

/// What a client has of a block. The revision and the lengths are enough to send only what was added since.
pub(super) struct LiveBase {
    pub(super) rev: String,
    pub(super) text: usize,
    pub(super) reasoning: usize,
    pub(super) thinking_tokens: Option<u64>,
    pub(super) updated_at_ms: Option<i64>,
}

#[derive(Clone)]
pub(super) struct LiveFrame {
    pub(super) block: LiveBlock,
    /// Since this revision, text was only added at the end.
    pub(super) append_since: u64,
    /// The size of the block as JSON.
    pub(super) encoded: usize,
}

impl std::ops::Deref for LiveFrame {
    type Target = LiveBlock;
    fn deref(&self) -> &LiveBlock {
        &self.block
    }
}

/// The size of an optional number in a JSON object: comma, quoted name, colon, digits.
fn optional_field_size(name: &str, value: Option<impl ToString>) -> usize {
    value.map_or(0, |value| name.len() + 4 + value.to_string().len())
}

impl LiveFrame {
    fn optional_fields_size(thinking_tokens: Option<u64>, updated_at_ms: Option<i64>) -> usize {
        optional_field_size("thinking_tokens", thinking_tokens) + optional_field_size("updated_at_ms", updated_at_ms)
    }

    pub(super) fn delta(&self, base: &LiveBase) -> Option<harness_types::events::LiveBlockDelta> {
        use harness_types::events::{LiveBlockDelta, LiveFieldChange};
        let rev = decimal(&base.rev).ok()?;
        if rev >= decimal(&self.rev).ok()? {
            return None;
        }
        let field = |value: &str, offset: usize| {
            if rev < self.append_since {
                return Some(LiveFieldChange::Replace(value.to_owned()));
            }
            value.get(offset..).filter(|s| !s.is_empty()).map(|s| LiveFieldChange::Append(s.to_owned()))
        };
        Some(LiveBlockDelta {
            session_id: self.session_id.clone(),
            message_id: self.message_id.clone(),
            base_rev: base.rev.clone(),
            rev: self.rev.clone(),
            text: field(&self.text, base.text),
            reasoning: field(&self.reasoning, base.reasoning),
            thinking_tokens: (self.thinking_tokens != base.thinking_tokens).then(|| self.thinking_tokens.unwrap_or(0)),
            updated_at_ms: (self.updated_at_ms != base.updated_at_ms).then(|| self.updated_at_ms.unwrap_or(0)),
        })
    }
}

impl Subscription {
    pub(super) fn sees_live(&self, b: &LiveBlock) -> bool {
        self.sessions.contains(&b.session_id)
    }

    pub(super) fn remember_live(&mut self, frame: Arc<LiveFrame>) {
        self.live_bases.insert(
            frame.message_id.clone(),
            LiveBase {
                rev: frame.rev.clone(),
                text: frame.text.len(),
                reasoning: frame.reasoning.len(),
                thinking_tokens: frame.thinking_tokens,
                updated_at_ms: frame.updated_at_ms,
            },
        );
    }
}

impl Dispatcher {
    /// The next revision of an answer that only grew at the end. A reader that still holds an older one keeps it.
    pub fn append_live(
        &self,
        session: &str,
        id: &str,
        rev: u64,
        text: &str,
        reasoning: &str,
        thinking_tokens: Option<u64>,
        updated_at_ms: Option<i64>,
    ) -> Result<()> {
        let mut state = self.state.lock().expect("dispatcher");
        if let Some(frame) = state.live.get_mut(id) {
            if frame.session_id != session || decimal(&frame.rev)?.checked_add(1) != Some(rev) {
                return Err(Error::invalid());
            }
            let added = text.get(frame.text.len()..).ok_or_else(Error::invalid)?;
            let thought = reasoning.get(frame.reasoning.len()..).ok_or_else(Error::invalid)?;
            let next = rev.to_string();
            // Measuring the whole block again for every token would be quadratic. The 4 are the quotes of the two texts.
            let encoded = frame.encoded
                - frame.rev.len()
                - LiveFrame::optional_fields_size(frame.thinking_tokens, frame.updated_at_ms)
                + next.len()
                + LiveFrame::optional_fields_size(thinking_tokens, updated_at_ms)
                + serde_json::to_vec(added)?.len()
                + serde_json::to_vec(thought)?.len()
                - 4;
            if encoded > ROW_BYTES {
                return Err(budget());
            }
            let frame = Arc::make_mut(frame);
            frame.block.text.push_str(added);
            frame.block.reasoning.push_str(thought);
            frame.block.thinking_tokens = thinking_tokens;
            frame.block.updated_at_ms = updated_at_ms;
            frame.block.rev = next;
            frame.encoded = encoded;
            drop(state);
            self.notify_change();
            return Ok(());
        }
        drop(state);
        self.set_live(LiveBlock {
            session_id: session.to_owned(),
            message_id: id.to_owned(),
            rev: rev.to_string(),
            text: text.to_owned(),
            reasoning: reasoning.to_owned(),
            thinking_tokens,
            updated_at_ms,
        })
    }

    pub fn set_live(&self, block: LiveBlock) -> Result<()> {
        if block.message_id.is_empty() || block.session_id.is_empty() || block.session_id == "global" {
            return Err(Error::invalid());
        }
        let encoded = serde_json::to_vec(&block)?.len();
        if encoded > ROW_BYTES {
            return Err(budget());
        }
        let rev = decimal(&block.rev)?;
        {
            let state = self.state.lock().expect("dispatcher");
            if let Some(old) = state.live.get(&block.message_id) {
                if old.session_id != block.session_id || decimal(&old.rev)? >= rev {
                    return Err(Error::invalid());
                }
            }
        }
        // Not under the lock: a read from the disk would stop every other answer and subscriber.
        if self.store.read_with(|c| is_finalized(c, &block.session_id, &block.message_id, i64::MAX as u64))? {
            return Err(Error::invalid());
        }
        let mut append_since = rev;
        let mut state = self.state.lock().expect("dispatcher");
        if let Some(old) = state.live.get(&block.message_id) {
            if old.session_id != block.session_id || decimal(&old.rev)? >= rev {
                return Err(Error::invalid());
            }
            if block.text.starts_with(&old.text) && block.reasoning.starts_with(&old.reasoning) {
                append_since = old.append_since;
            }
        }
        state.live.insert(block.message_id.clone(), Arc::new(LiveFrame { block, append_since, encoded }));
        drop(state);
        self.notify_change();
        Ok(())
    }

    /// Removes the block of one message. The next turn of the session may already have a block of its own.
    pub fn clear_live_message(&self, session_id: &str, message_id: &str) -> Result<()> {
        self.state
            .lock()
            .expect("dispatcher")
            .live
            .retain(|_, b| !(b.session_id == session_id && b.message_id == message_id));
        self.notify_change();
        Ok(())
    }

    /// The messages of a session that are being written, for tests.
    pub fn live_message_ids(&self, session_id: &str) -> Vec<String> {
        let mut ids: Vec<String> = self
            .state
            .lock()
            .expect("dispatcher")
            .live
            .values()
            .filter(|b| b.session_id == session_id)
            .map(|b| b.message_id.clone())
            .collect();
        ids.sort();
        ids
    }

    pub fn remove_session_live(&self, session_id: &str) {
        let mut state = self.state.lock().expect("dispatcher");
        state.live.retain(|_, b| b.session_id != session_id);
        drop(state);
        self.content_cursor.lock().expect("content cursor").take_if(|c| c.sid == session_id);
        self.notify_change();
    }

    pub(super) fn freeze_live(
        state: &State,
        subscription: &Subscription,
        changed: bool,
    ) -> Result<VecDeque<Arc<LiveFrame>>> {
        let mut out = VecDeque::new();
        for b in state.live.values().filter(|b| subscription.sees_live(b)) {
            if changed
                && subscription.live_bases.get(&b.message_id).map(|base| base.rev.as_str()) == Some(b.rev.as_str())
            {
                continue;
            }
            if out.len() == LIVE_HANDLES {
                return Err(budget());
            }
            out.push_back(Arc::clone(b));
        }
        Ok(out)
    }
}
