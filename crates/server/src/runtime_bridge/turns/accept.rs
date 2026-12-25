//! turn.send: an input is checked, stored and only then given to the actor of its session.

use super::persistence::lookup_dedupe_async;
use super::*;
use crate::attachments;
use harness_store::attachments::Attachment;
use harness_store::event_log::{append_in_tx, NewEvent};
use harness_store::StoreError;
use harness_types::{BlobRef, ModelSelector, OverrideDuration};
use rusqlite::Transaction;

/// What the client sent, after the checks that need no other service.
struct SentInput {
    /// What the model gets. The attachments are part of it.
    blocks: Vec<Block>,
    /// What the user wrote, as the clients show it.
    display_blocks: Vec<Block>,
    text: String,
    attachments: Vec<Attachment>,
    steer: bool,
    skip_prefetch: bool,
    /// The model or the tier for this turn only.
    selector: Option<ModelSelector>,
}

impl RuntimeService {
    pub async fn turn_send(&self, device: &Device, params: Value) -> Result<Value> {
        self.wait_hot_drain().await?;
        let cmd = parse_idempotent_command(device, "turn.send", &params)?;
        let session_id = params.get("session_id").and_then(Value::as_str).ok_or_else(Error::invalid)?.to_owned();
        self.reject_while_rewinding(&session_id)?;
        let (service, sid) = (self.clone(), session_id.clone());
        let (input, handle) = crate::blocking(move || SentInput::read(&service, &sid, &params)).await?;

        // The provider and the attachments are checked before the gate of the session is taken: a slow provider must
        // not hold up the other work of the session.
        if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }
        self.reject_while_rewinding(&session_id)?;
        let tier = input.selector.as_ref().and_then(|selector| selector.tier);
        let model = input.selector.as_ref().and_then(|selector| selector.explicit_model.as_deref());
        self.validate_selected_provider(&handle, &session_id, tier, model).await?;
        let attachment_delivery =
            attachments::validate_model(self, &handle, &session_id, tier, model, &input.blocks).await?;
        let gate = self.lock_session_gate_undrained(&session_id).await?;
        if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }
        self.reject_while_rewinding(&session_id)?;

        let (service, device_id) = (self.clone(), DeviceId::new(&device.id));
        crate::blocking(move || {
            // Keep the gate and admission together with the durable write even if the socket closes.
            let _gate = gate;
            let input_id = format!("inp_{}", auth::random_secret()?);
            let message_id = harness_types::MessageId::new(format!("umsg_{}", auth::random_secret()?));
            let (acceptance, replayed) =
                input.store(&service, &cmd, &session_id, &device_id, (&input_id, &message_id), attachment_delivery)?;
            if !replayed {
                input.schedule(&service, &session_id, handle, device_id, input_id, message_id);
            }
            service.registry.bridge_mcp.wake_jobs(&session_id);
            Ok(acceptance)
        })
        .await
    }
}

impl SentInput {
    fn read(service: &RuntimeService, sid: &str, params: &Value) -> Result<(Self, SessionActorHandle)> {
        // An archived session takes no new input and gets no actor; unarchiving stays an explicit user action.
        if sessions::is_archived(&service.store, sid)? {
            return Err(Error::rpc(-32019, "SESSION_ARCHIVED"));
        }
        let (blocks, attachments) = attachments::resolve(&service.store, sid, params, auth::now_ms())?;
        let display_blocks: Vec<Block> = serde_json::from_value(params["content"].clone())?;
        let steer = match params.get("delivery").and_then(Value::as_str) {
            None | Some("queue") => false,
            Some("steer") => true,
            Some(_) => return Err(Error::invalid()),
        };
        let choice = |key: &str| params.get(key).and_then(Value::as_str);
        let tier = choice("tier_override").map(parse_tier).transpose()?;
        let explicit_model = choice("model_override").map(str::to_owned);
        let thinking = choice("thinking_override").map(parse_thinking).transpose()?;
        let chosen = tier.is_some() || explicit_model.is_some() || thinking.is_some();
        if sessions::is_child_session(&service.store, sid)? {
            return Err(Error::rpc(-32602, "PRIVATE_SUBAGENT_SESSION"));
        }
        let handle = service.ensure_session(sid)?;
        let input = Self {
            text: attachments::plain_text(&display_blocks),
            blocks,
            display_blocks,
            attachments,
            steer,
            skip_prefetch: params.get("skip_prefetch").and_then(Value::as_bool).unwrap_or(false),
            selector: chosen.then_some(ModelSelector {
                tier,
                explicit_model,
                thinking,
                duration: OverrideDuration::Turn,
            }),
        };
        Ok((input, handle))
    }

    /// A plain queued text can be withdrawn while it waits.
    fn cancelable(&self) -> bool {
        !self.steer
            && self.selector.is_none()
            && self.attachments.is_empty()
            && !self.text.trim().is_empty()
            && self.display_blocks.iter().all(|block| matches!(block, Block::Text { .. }))
    }

    /// Stores the input, its message and the answer to this command together. Returns that answer, and whether the
    /// command had been accepted before.
    fn store(
        &self,
        service: &RuntimeService,
        cmd: &IdempotentCommand,
        sid: &str,
        device: &DeviceId,
        (input_id, message_id): (&str, &harness_types::MessageId),
        attachment_delivery: &str,
    ) -> Result<(Value, bool)> {
        let put = |blocks: &[Block]| -> Result<BlobRef> {
            Ok(service.store.put_blob(&serde_json::to_vec(blocks)?, "application/json")?)
        };
        let (content_ref, display_content_ref) = (put(&self.blocks)?, put(&self.display_blocks)?);
        let payload = json!({
            "input_id": input_id,
            "message_id": message_id,
            "command_id": cmd.command_id.as_str(),
            "text": self.text.chars().take(4000).collect::<String>(),
            "content_deferred": self.text.chars().count()>4000,
            "content_ref": content_ref,
            "model_content_ref": content_ref,
            "display_content_ref": display_content_ref,
            "requested_delivery": if self.steer { "steer" } else { "queue" },
            "cancelable_before_dispatch": self.cancelable(),
            "admission_version": 1,
            "skip_prefetch": self.skip_prefetch,
            "override_selector": self.selector,
            "device_id": device,
            "attachments": self.attachments,
            "attachment_delivery": attachment_delivery,
        });
        let event_id = format!("evt_{}", auth::random_secret()?);
        let title_event_id = format!("evt_{}", auth::random_secret()?);
        let attachment_ids: Vec<String> = self.attachments.iter().map(|attachment| attachment.id.clone()).collect();
        let (cmd, sid, text) = (cmd.clone(), sid.to_owned(), self.text.clone());
        let (input_id, message_id) = (input_id.to_owned(), message_id.as_str().to_owned());
        let now = auth::now_ms();
        service.dispatcher.commit(move |store| {
            let write = store.write_with(move |tx, _| {
                if let Some(accepted) = query_dedupe_in_tx(tx, &cmd)? {
                    return Ok((accepted, true));
                }
                harness_store::attachments::claim_in_tx(tx, &sid, &attachment_ids)?;
                let enqueued = append_in_tx(
                    tx,
                    &NewEvent {
                        event_id: &event_id,
                        stream_id: &sid,
                        kind: "input.enqueued",
                        at_ms: now,
                        operation_id: None,
                        run_id: None,
                        payload: &payload,
                    },
                )?;
                tx.execute(
                    "INSERT INTO event_blob(event_id,blob_hash,purpose) VALUES
                     (?1,?2,'input_model_content'), (?1,?3,'input_display_content')",
                    (&event_id, &content_ref.blake3, &display_content_ref.blake3),
                )?;
                let summary: String = text.chars().take(160).collect();
                tx.execute(
                    "INSERT INTO message (
                        id, session_id, run_id, role, finalized_seq, body_hash,
                        skeletal_summary, is_pinned, complete, source_event_id
                     ) VALUES (?1, ?2, NULL, 'user', ?3, ?4, ?5, 0, 1, ?6)",
                    (&message_id, &sid, enqueued.seq as i64, &content_ref.blake3, &summary, &event_id),
                )?;
                let titled = title_from_first_message(tx, &sid, &text, &title_event_id, now)?;
                let acceptance = json!({
                    "input_id": input_id,
                    "seq": titled.unwrap_or(enqueued.seq).to_string(),
                    "status": "queued",
                    "effective_at": "next_turn",
                });
                insert_dedupe_in_tx(tx, &cmd, enqueued.gseq, &serde_json::to_string(&acceptance)?)?;
                Ok((acceptance, false))
            });
            write.map_err(Error::from)
        })
    }

    fn schedule(
        self,
        service: &RuntimeService,
        sid: &str,
        handle: SessionActorHandle,
        device: DeviceId,
        input_id: String,
        message_id: harness_types::MessageId,
    ) {
        let policy = if self.steer {
            harness_runtime::InputPolicy::Steer
        } else if self.selector.is_none() && self.attachments.is_empty() {
            harness_runtime::InputPolicy::Queue
        } else {
            harness_runtime::InputPolicy::NextTurn
        };
        let mut request = TurnRequest::new(attachments::plain_text(&self.blocks))
            .with_input_id(input_id.clone())
            .with_content(self.blocks);
        request.accepted_message_id = Some(message_id);
        request.override_selector = self.selector;
        if let Err(error) = service.schedule_accepted_input(sid, handle, request, policy, device, self.skip_prefetch) {
            cancel_input(&service.dispatcher, sid, &input_id, &error);
        }
    }
}

/// The first message of the user replaces a placeholder title; only the server decides titles. Returns the number of
/// the event if it did.
fn title_from_first_message(
    tx: &Transaction<'_>,
    sid: &str,
    text: &str,
    event_id: &str,
    now: i64,
) -> std::result::Result<Option<u64>, StoreError> {
    let current: String = tx.query_row("SELECT title FROM session WHERE id=?1", [sid], |row| row.get(0))?;
    let Some(title) = is_placeholder_session_title(&current).then(|| derive_session_title(text)).flatten() else {
        return Ok(None);
    };
    tx.execute("UPDATE session SET title=?1, updated_at_ms=?2 WHERE id=?3", (&title, now, sid))?;
    let payload = json!({
        "session_id": sid,
        "patch": { "title": title },
        "revision_reason": "first_user_message",
    });
    let changed = NewEvent {
        event_id,
        stream_id: sid,
        kind: "session.changed",
        at_ms: now,
        operation_id: None,
        run_id: None,
        payload: &payload,
    };
    Ok(Some(append_in_tx(tx, &changed)?.seq))
}
