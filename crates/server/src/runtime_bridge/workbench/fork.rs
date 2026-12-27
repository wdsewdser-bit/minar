//! session.fork: a new session that starts from a point of another one.

use super::*;
use crate::bridge_mcp::window::experience;
use crate::replay::list_session_in_tx;
use harness_runtime::rewind::reconstruct_session_context_up_to;
use harness_store::event_log::{append_in_tx, append_projected_in_tx, AppendedEvent, NewEvent};
use harness_store::{link_event_blob_in_tx, StoreError};
use harness_types::{BlobRef, EpochId};
use rusqlite::{Connection, OptionalExtension, Transaction};

impl RuntimeService {
    /// Makes a session with the messages, the notes and the files that another one had at an event or a checkpoint.
    /// The context is the same byte for byte, so the branch uses the prompt cache of its source.
    pub async fn session_fork(&self, device: &Device, params: Value) -> Result<Value> {
        let cmd = parse_idempotent_command(device, "session.fork", &params)?;
        if let Some(reply) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(reply);
        }
        let request = ForkRequest::parse(&params)?;
        let gate = self.lock_session_gate_undrained(&request.session).await?;
        let (store, dispatcher) = (self.store.clone(), self.dispatcher.clone());
        // Reading a long session and storing it again takes a while.
        crate::blocking(move || {
            let _gate = gate;
            let branch = Branch::prepare(&store, request)?;
            dispatcher.commit(|store| store.write_with(move |tx, _| branch.write(tx, &cmd)).map_err(Error::from))
        })
        .await
    }
}

struct ForkRequest {
    session: String,
    /// Where to start: at a checkpoint, else after this event, else at the end.
    checkpoint: Option<String>,
    seq: Option<u64>,
    title: Option<String>,
}

impl ForkRequest {
    fn parse(params: &Value) -> Result<Self> {
        let session = params["session_id"].as_str().filter(|id| valid_id(id) && *id != "global");
        let checkpoint = match &params["from_checkpoint_id"] {
            Value::Null => None,
            id => Some(id.as_str().filter(|id| valid_id(id)).ok_or_else(Error::invalid)?.to_owned()),
        };
        let seq = match &params["from_seq"] {
            Value::Null => None,
            Value::String(seq) => Some(decimal(seq)?),
            seq => Some(seq.as_u64().ok_or_else(Error::invalid)?),
        };
        Ok(Self {
            session: session.ok_or_else(Error::invalid)?.to_owned(),
            checkpoint,
            seq,
            title: text_param(params, "title").filter(|title| title.len() <= 200).map(str::to_owned),
        })
    }
}

/// The session that a branch comes from, as its row stands.
struct ForkSource {
    session: String,
    workspace: String,
    workspace_path: String,
    title: String,
    baseline_tier: String,
    active_tier: String,
    backend: String,
    model: String,
    thinking: String,
    features: String,
    policy: String,
    settings: String,
    /// The last event that the branch takes over.
    seq: u64,
}

impl ForkSource {
    fn load(db: &Connection, request: &ForkRequest) -> std::result::Result<Self, StoreError> {
        let not_found = |entity, id: &str| StoreError::NotFound { entity, id: id.to_owned() };
        let mut source = db
            .query_row(
                "SELECT s.id, s.workspace_id, w.path_display, s.title, s.baseline_tier, s.active_tier, s.backend_id,
                        s.model_id, s.current_thinking, s.features_json, s.policy_json, s.settings_json, st.last_seq
                 FROM session s
                 JOIN workspace w ON w.id = s.workspace_id
                 JOIN stream st ON st.id = s.id
                 WHERE s.id = ?1 AND s.state <> 'deleted'",
                [&request.session],
                |row| {
                    Ok(Self {
                        session: row.get(0)?,
                        workspace: row.get(1)?,
                        workspace_path: row.get(2)?,
                        title: row.get(3)?,
                        baseline_tier: row.get(4)?,
                        active_tier: row.get(5)?,
                        backend: row.get(6)?,
                        model: row.get(7)?,
                        thinking: row.get(8)?,
                        features: row.get(9)?,
                        policy: row.get(10)?,
                        settings: row.get(11)?,
                        seq: row.get(12)?,
                    })
                },
            )
            .optional()?
            .ok_or_else(|| not_found("session", &request.session))?;
        if let Some(id) = &request.checkpoint {
            source.seq = db
                .query_row(
                    "SELECT through_seq FROM checkpoint WHERE session_id = ?1 AND id = ?2",
                    (&source.session, id),
                    |row| row.get(0),
                )
                .optional()?
                .ok_or_else(|| not_found("checkpoint", id))?;
        } else if let Some(seq) = request.seq {
            if seq > source.seq {
                return Err(StoreError::InvalidArgument(format!("the session has no event {seq}")));
            }
            source.seq = seq;
        }
        Ok(source)
    }

    /// The settings of a branch. It belongs to the user: what an automation set for its own run stays behind.
    fn branch_settings(&self, checkpoint: Option<&str>) -> Result<String> {
        let mut settings: Value = serde_json::from_str(&self.settings)?;
        if let Some(settings) = settings.as_object_mut() {
            for key in ["origin", "automation_id", "completion_markers", "child_override", "makefun_child"] {
                settings.remove(key);
            }
            let from = json!({ "session_id": self.session, "seq": self.seq.to_string(), "checkpoint_id": checkpoint });
            settings.insert("forked_from".to_owned(), from);
        }
        Ok(settings.to_string())
    }
}

/// A new session, ready to be written in one transaction.
struct Branch {
    id: String,
    title: String,
    settings: String,
    source: ForkSource,
    epoch: (u64, EpochId),
    messages: Vec<(Message, BlobRef)>,
    context: BlobRef,
    at_ms: i64,
}

impl Branch {
    fn prepare(store: &Store, request: ForkRequest) -> Result<Self> {
        let source = store.read_with(|db| ForkSource::load(db, &request))?;
        let session = SessionId::new(&source.session);
        let context =
            reconstruct_session_context_up_to(store, &session, Some(source.seq), None).map_err(runtime_rpc_error)?;
        let spec = store.put_blob(&serde_json::to_vec(&context.branch_spec(source.seq))?, "application/json")?;
        let store_message = |message: Message| {
            let body = store.put_blob(&serde_json::to_vec(&message)?, "application/json")?;
            Ok((message, body))
        };
        Ok(Self {
            id: format!("ses_{}", auth::random_secret()?),
            title: request.title.unwrap_or_else(|| format!("{} (Fork)", source.title)),
            settings: source.branch_settings(request.checkpoint.as_deref())?,
            epoch: (context.tower_state.epoch_no, context.tower_state.epoch_id),
            messages: context.window_messages.into_iter().map(store_message).collect::<Result<_>>()?,
            context: spec,
            at_ms: auth::now_ms(),
            source,
        })
    }

    fn write(&self, tx: &Transaction<'_>, cmd: &IdempotentCommand) -> std::result::Result<Value, StoreError> {
        if let Some(reply) = query_dedupe_in_tx(tx, cmd)? {
            return Ok(reply);
        }
        self.insert_session(tx)?;
        append_in_tx(tx, &self.event(&self.event_id("created"), "session.created", &self.created()?))?;
        for (index, (message, body)) in self.messages.iter().enumerate() {
            self.copy_message(tx, index, message, body)?;
        }
        self.copy_experience(tx)?;
        let seq = self.activate_context(tx)?.seq;
        self.copy_notes(tx)?;
        self.copy_files(tx)?;
        let listed = list_session_in_tx(tx, &self.event_id("listed"), &self.id, &self.title, self.at_ms)?;
        let reply = json!({
            "session_id": self.id,
            "parent_session_id": self.source.session,
            "forked_from_seq": self.source.seq.to_string(),
            "title": self.title,
            "workspace_id": self.source.workspace,
            "seq": seq.to_string(),
        });
        insert_dedupe_in_tx(tx, cmd, listed.gseq, &reply.to_string())?;
        Ok(reply)
    }

    fn event_id(&self, what: &str) -> String {
        format!("evt_fork_{what}_{}", self.id)
    }

    fn event<'a>(&'a self, event_id: &'a str, kind: &'a str, payload: &'a Value) -> NewEvent<'a> {
        let at_ms = self.at_ms;
        NewEvent { event_id, stream_id: &self.id, kind, at_ms, operation_id: None, run_id: None, payload }
    }

    /// Marks the ids of copied messages and notes. The start of the session id is enough for that.
    fn tag(&self) -> &str {
        &self.id[..12]
    }

    fn insert_session(&self, tx: &Transaction<'_>) -> std::result::Result<(), StoreError> {
        let source = &self.source;
        tx.execute("INSERT INTO stream (id, kind, last_seq) VALUES (?1, 'session', 0)", [&self.id])?;
        tx.execute(
            "INSERT INTO session (
                id, workspace_id, title, baseline_tier, active_tier, backend_id, model_id, current_thinking,
                epoch_no, features_json, policy_json, settings_json, state, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'idle', ?13, ?13)",
            (
                &self.id,
                &source.workspace,
                &self.title,
                &source.baseline_tier,
                &source.active_tier,
                &source.backend,
                &source.model,
                &source.thinking,
                self.epoch.0,
                &source.features,
                &source.policy,
                &self.settings,
                self.at_ms,
            ),
        )?;
        // What programs have stored has no history: the branch gets it as it is now.
        for kind in ["auto_selection", "run_code_stored"] {
            tx.execute(
                "INSERT INTO meta (key, value_json) SELECT ?3 || ':' || ?1, value_json FROM meta WHERE key = ?3 || ':' || ?2",
                (&self.id, &source.session, kind),
            )?;
        }
        Ok(())
    }

    fn created(&self) -> std::result::Result<Value, StoreError> {
        let source = &self.source;
        let features: Value = serde_json::from_str(&source.features)?;
        let policy: Value = serde_json::from_str(&source.policy)?;
        Ok(json!({
            "session_id": self.id,
            "workspace_id": source.workspace,
            "workspace_path": source.workspace_path,
            "title": self.title,
            "baseline_tier": source.baseline_tier,
            "active_tier": source.active_tier,
            "backend": source.backend,
            "model": source.model,
            "thinking": source.thinking,
            "features": features,
            "policy_id": policy["policy_id"].as_str().unwrap_or("default"),
            "forked_from_session_id": source.session,
            "forked_from_seq": source.seq.to_string(),
        }))
    }

    /// Copies a message with an event of its own: the page draws the conversation from the events.
    fn copy_message(
        &self,
        tx: &Transaction<'_>,
        index: usize,
        message: &Message,
        body: &BlobRef,
    ) -> std::result::Result<(), StoreError> {
        let event_id = self.event_id(&format!("msg_{index}"));
        let message_id = format!("fork_{}_{index}_{}", self.tag(), message.id.as_str());
        // Replay decodes the full event; a missing field drops the message from the model window.
        let payload = json!({
            "message_id": message_id,
            "role": message.role,
            "content_ref": body,
            "extracted_notes": [],
            "finish": if message.complete { "stop" } else { "partial" },
            "complete": message.complete,
            "is_pinned": message.is_pinned,
        });
        let appended = append_in_tx(tx, &self.event(&event_id, "message.finalized", &payload))?;
        // The branch owns images and tool artifacts too, so they outlive the source.
        for block in &message.blocks {
            let (images, blob): (&[harness_types::ToolImage], _) = match block {
                Block::Image { blob, .. } => (&[], Some(blob)),
                Block::ToolResult { images, artifact_ref, .. } => (images, artifact_ref.as_ref()),
                _ => continue,
            };
            for blob in images.iter().map(|image| &image.blob).chain(blob) {
                link_event_blob_in_tx(tx, &event_id, &blob.blake3, "output")?;
            }
        }
        let role = match message.role {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
            Role::System => "system_squash",
        };
        tx.execute(
            "INSERT INTO message (
                id, session_id, role, finalized_seq, body_hash, skeletal_summary, is_pinned, complete, source_event_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            (
                &message_id,
                &self.id,
                role,
                appended.seq,
                &body.blake3,
                &message.skeletal_summary,
                message.is_pinned,
                message.complete,
                &event_id,
            ),
        )?;
        Ok(())
    }

    /// The last event of a new branch: replay starts from the context it names.
    fn activate_context(&self, tx: &Transaction<'_>) -> std::result::Result<AppendedEvent, StoreError> {
        let payload = json!({
            "epoch_id": self.epoch.1,
            "reason": "initial",
            "context_spec_ref": self.context,
            "previous_epoch_id": null,
        });
        append_projected_in_tx(tx, &self.event(&self.event_id("context"), "context.activated", &payload))
    }

    /// The numbered notes of the model live in the events of the source: the branch starts with those it had at the cut.
    fn copy_experience(&self, tx: &Transaction<'_>) -> std::result::Result<(), StoreError> {
        let cut = i64::try_from(self.source.seq).unwrap_or(i64::MAX);
        if let Some(notes) = experience::Pool::load(tx, &self.source.session, cut)?.snapshot() {
            append_in_tx(tx, &self.event(&self.event_id("experience"), experience::EVENT, &notes))?;
        }
        Ok(())
    }

    /// Entries of the model are revisions that are only added: the branch gets the latest one of each task at its start.
    /// A note of the user is changed in place, so it comes along as it is now. Every reader of the ledger knows the
    /// entries of the model by the start of their id.
    fn copy_notes(&self, tx: &Transaction<'_>) -> std::result::Result<(), StoreError> {
        tx.execute(
            "WITH source AS (
                SELECT n.*, n.id LIKE 'bridge-ledger-%' AS revision,
                       ROW_NUMBER() OVER (PARTITION BY n.id LIKE 'bridge-ledger-%', n.task_key ORDER BY e.seq DESC) AS age
                FROM ledger_note n JOIN event e ON e.event_id = n.source_event_id
                WHERE n.session_id = ?2 AND (n.id NOT LIKE 'bridge-ledger-%' OR e.seq <= ?3)
                  AND COALESCE(n.evidence_seq, 0) <= ?3
             )
             INSERT INTO ledger_note (
                id, session_id, kind, task_key, status, content, evidence_seq, is_pinned, source_event_id,
                created_at_ms, updated_at_ms
             )
             SELECT CASE WHEN revision THEN 'bridge-ledger-' ELSE '' END || 'fork_' || ?4 || '_' || id, ?1, kind, task_key,
                    status, content, evidence_seq, is_pinned, ?5, created_at_ms, updated_at_ms
             FROM source WHERE NOT revision OR age = 1",
            (&self.id, &self.source.session, self.source.seq, self.tag(), self.event_id("context")),
        )?;
        Ok(())
    }

    fn copy_files(&self, tx: &Transaction<'_>) -> std::result::Result<(), StoreError> {
        tx.execute(
            "INSERT INTO file_workset (
                workspace_id, session_id, path_key, path_display, current_blob_hash, rev_short, last_touched_seq,
                is_hot, is_pinned, updated_at_ms
             )
             SELECT workspace_id, ?1, path_key, path_display, current_blob_hash, rev_short, last_touched_seq,
                    is_hot, is_pinned, updated_at_ms
             FROM file_workset WHERE session_id = ?2 AND last_touched_seq <= ?3",
            (&self.id, &self.source.session, self.source.seq),
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
