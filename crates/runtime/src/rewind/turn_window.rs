//! A turn checkpoint names the stored body of each window message instead of repeating the window.
//!
//! Versions that do not know the list read a spec with an empty window. They then take the window
//! of an older spec and replay the message events on top of it, as for any spec without a window.

use harness_store::Transaction;

use super::*;

#[derive(Serialize)]
struct TurnSpec<'a> {
    #[serde(flatten)]
    spec: &'a ContextSpecPayload,
    active_message_refs: Vec<&'a str>,
}

#[derive(Default, Deserialize)]
struct TurnSpecRefs {
    #[serde(default)]
    active_message_refs: Vec<String>,
}

/// The messages of a window as hashes of their bodies.
pub(super) struct WindowRefs {
    refs: Vec<(MessageId, String)>,
    /// Bodies the session does not hold yet: a message changed after it was stored, for example by
    /// a pin, or it came from another session.
    missing: BTreeMap<String, Vec<u8>>,
}

impl WindowRefs {
    /// Serializes the whole window, so it runs before the write transaction.
    pub(super) fn of(store: &Store, session_id: &SessionId, window: &[Message]) -> Result<Self, RuntimeError> {
        let mut refs = Vec::with_capacity(window.len());
        for msg in window {
            refs.push((msg.id.clone(), body_hash(&message_body(msg)?)));
        }
        let held = store.read_with(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM message WHERE id=?1 AND session_id=?3 AND body_hash=?2)
                     OR EXISTS(SELECT 1 FROM checkpoint_blob b JOIN checkpoint c ON c.id=b.checkpoint_id
                               WHERE b.blob_hash=?2 AND c.session_id=?3)",
            )?;
            refs.iter()
                .map(
                    |(id, hash)| Ok(stmt.query_row((id.as_str(), hash, session_id.as_str()), |r| r.get::<_, bool>(0))?),
                )
                .collect::<Result<Vec<_>, StoreError>>()
        })?;
        let mut missing = BTreeMap::new();
        for ((msg, (_, hash)), held) in window.iter().zip(&refs).zip(held) {
            if !held {
                missing.insert(hash.clone(), message_body(msg)?);
            }
        }
        Ok(Self { refs, missing })
    }

    /// Adds the messages the turn just stored. One with a known id replaces the older message.
    pub(super) fn add_stored(&mut self, events: &[(u64, PersistentEvent)]) {
        for (_, event) in events {
            let PersistentEvent::MessageFinalized { message_id, content_ref, .. } = event else { continue };
            let hash = content_ref.blake3.clone();
            match self.refs.iter_mut().find(|(id, _)| id == message_id) {
                Some((_, old)) => {
                    self.missing.remove(old);
                    *old = hash;
                }
                None => self.refs.push((message_id.clone(), hash)),
            }
        }
    }

    pub(super) fn spec_bytes(&self, spec: &ContextSpecPayload) -> Result<Vec<u8>, StoreError> {
        let active_message_refs = self.refs.iter().map(|(_, hash)| hash.as_str()).collect();
        Ok(serde_json::to_vec(&TurnSpec { spec, active_message_refs })?)
    }

    /// Stores the missing bodies and ties them to the checkpoint: they stay until the session goes.
    pub(super) fn store_missing(
        &self,
        tx: &Transaction<'_>,
        root_dir: &Path,
        checkpoint_id: &CheckpointId,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        for (hash, body) in &self.missing {
            insert_blob_in_tx!(tx, root_dir, body, "application/json", now_ms)?;
            tx.execute(
                "INSERT INTO checkpoint_blob(checkpoint_id, blob_hash) VALUES (?1, ?2)",
                (checkpoint_id.as_str(), hash),
            )?;
        }
        Ok(())
    }
}

/// Reads a stored spec with its window. `None` if there is no such spec or it cannot be decoded.
pub(super) fn load_spec(store: &Store, hash: &str) -> Result<Option<ContextSpecPayload>, RuntimeError> {
    let Some(bytes) = store.get_blob(hash)? else { return Ok(None) };
    let Ok(mut spec) = serde_json::from_slice::<ContextSpecPayload>(&bytes) else { return Ok(None) };
    if spec.active_messages.is_empty() {
        let refs = serde_json::from_slice::<TurnSpecRefs>(&bytes).unwrap_or_default().active_message_refs;
        spec.active_messages = read_window(store, hash, &refs)?;
    }
    Ok(Some(spec))
}

/// All messages or none: with an empty window, replay goes on from the message events, which is
/// better than a window with a hole.
fn read_window(store: &Store, spec: &str, refs: &[String]) -> Result<Vec<Message>, RuntimeError> {
    let mut window = Vec::with_capacity(refs.len());
    for hash in refs {
        let message = store.get_blob(hash)?.and_then(|body| serde_json::from_slice(&body).ok());
        let Some(message) = message else {
            eprintln!("context spec {spec}: message body {hash} is missing, reading the message events instead");
            return Ok(Vec::new());
        };
        window.push(message);
    }
    Ok(window)
}

fn message_body(msg: &Message) -> Result<Vec<u8>, RuntimeError> {
    serde_json::to_vec(msg).map_err(|err| RuntimeError::Store(format!("message {}: {err}", msg.id)))
}

fn body_hash(body: &[u8]) -> String {
    BlobRef::from_bytes(body, "application/json").blake3
}
