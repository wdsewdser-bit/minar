//! turn.send: an input is checked, stored and only then given to the actor of its session.

use super::persistence::lookup_dedupe_async;
use super::*;
use harness_store::event_log::{append_in_tx, NewEvent};

impl RuntimeService {
    pub async fn turn_send(&self, device: &Device, params: Value) -> Result<Value> {
        self.wait_hot_drain().await?;
        let cmd = parse_idempotent_command(device, "turn.send", &params)?;

        let session_id = params.get("session_id").and_then(Value::as_str).ok_or_else(Error::invalid)?.to_owned();
        self.reject_while_rewinding(&session_id)?;
        let service = self.clone();
        let sid = session_id.clone();
        let (
            blocks,
            attachments,
            handle,
            display_blocks,
            user_text,
            skip_prefetch,
            delivery,
            tier_ov,
            model_ov,
            thinking_ov,
        ) = crate::blocking(move || {
            // An archived session takes no new input and gets no actor; unarchiving stays an explicit user action.
            if sessions::is_archived(&service.store, &sid)? {
                return Err(Error::rpc(-32019, "SESSION_ARCHIVED"));
            }
            let (blocks, attachments) = crate::attachments::resolve(&service.store, &sid, &params, auth::now_ms())?;
            let display_blocks: Vec<Block> = serde_json::from_value(params["content"].clone())?;
            let user_text = crate::attachments::plain_text(&display_blocks);
            let skip_prefetch = params.get("skip_prefetch").and_then(Value::as_bool).unwrap_or(false);
            let delivery = params.get("delivery").and_then(Value::as_str).unwrap_or("queue").to_owned();
            if !matches!(delivery.as_str(), "queue" | "steer") {
                return Err(Error::invalid());
            }

            let tier_ov = params.get("tier_override").and_then(Value::as_str).map(parse_tier).transpose()?;
            let model_ov = params.get("model_override").and_then(Value::as_str).map(str::to_owned);
            let thinking_ov =
                params.get("thinking_override").and_then(Value::as_str).map(parse_thinking).transpose()?;
            if sessions::is_api_child(&service.store, &sid)? {
                return Err(Error::rpc(-32602, "PRIVATE_SUBAGENT_SESSION"));
            }
            let handle = service.ensure_session(&sid)?;
            Ok((
                blocks,
                attachments,
                handle,
                display_blocks,
                user_text,
                skip_prefetch,
                delivery,
                tier_ov,
                model_ov,
                thinking_ov,
            ))
        })
        .await?;
        // Validate provider and attachment compatibility BEFORE acquiring the per-session
        // admission gate so async provider probes never hold any gate lock or stall other sessions.
        if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }
        self.reject_while_rewinding(&session_id)?;
        self.validate_selected_provider(&handle, &session_id, tier_ov, model_ov.as_deref()).await?;
        let attachment_delivery =
            crate::attachments::validate_model(self, &handle, &session_id, tier_ov, model_ov.as_deref(), &blocks)
                .await?;
        let update_guard = self.lock_session_gate_undrained(&session_id).await?;
        if let Some(replayed) = lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(replayed);
        }
        self.reject_while_rewinding(&session_id)?;

        let service = self.clone();
        let device = device.clone();
        crate::blocking(move || {
            // Keep the gate and admission together with the durable write even if the socket closes.
            let _update_guard = update_guard;
            let input_id = format!("inp_{}", auth::random_secret()?);
            let now = auth::now_ms();
            let content_ref = service.store.put_blob(&serde_json::to_vec(&blocks)?, "application/json")?;
            let display_content_ref =
                service.store.put_blob(&serde_json::to_vec(&display_blocks)?, "application/json")?;
            let attachment_ids: Vec<String> = attachments.iter().map(|a| a.id.clone()).collect();
            let evt_id = format!("evt_{}", auth::random_secret()?);
            let user_msg_id = format!("umsg_{}", auth::random_secret()?);

            // Commit input.enqueued, user message row, and full acceptance in command_dedupe atomically.
            let sid_tx = session_id.clone();
            let inp_tx = input_id.clone();
            let dev_tx = device.id.clone();
            let auto_title_text = user_text.clone();
            let title_evt_id = format!("evt_{}", auth::random_secret()?);
            let override_sel = if tier_ov.is_some() || model_ov.is_some() || thinking_ov.is_some() {
                Some(harness_types::ModelSelector {
                    tier: tier_ov,
                    explicit_model: model_ov,
                    thinking: thinking_ov,
                    duration: harness_types::OverrideDuration::Turn,
                })
            } else {
                None
            };
            let cancelable_before_dispatch = delivery == "queue"
                && override_sel.is_none()
                && attachments.is_empty()
                && !user_text.trim().is_empty()
                && display_blocks.iter().all(|block| matches!(block, Block::Text { .. }));
            let payload = json!({
                "input_id": inp_tx,
                "message_id": user_msg_id,
                "command_id": cmd.command_id.as_str(),
                "text": user_text.chars().take(4000).collect::<String>(),
                "content_deferred": user_text.chars().count()>4000,
                "content_ref": content_ref,
                "model_content_ref": content_ref,
                "display_content_ref": display_content_ref,
                "requested_delivery": delivery,
                "cancelable_before_dispatch": cancelable_before_dispatch,
                "admission_version": 1,
                "skip_prefetch": skip_prefetch,
                "override_selector": override_sel,
                "device_id": dev_tx,
                "attachments": attachments,
                "attachment_delivery": attachment_delivery,
            });
            let body_hash = content_ref.blake3.clone();
            let display_body_hash = display_content_ref.blake3;
            let accepted_message_id = harness_types::MessageId::new(&user_msg_id);
            let u_summary: String = user_text.chars().take(160).collect();
            let cmd_clone = cmd.clone();

            let (acceptance, was_replayed) = service.dispatcher.commit(move |store| {
                store
                    .write_with(move |tx, _| {
                        if let Some(prev) = query_dedupe_in_tx(tx, &cmd_clone)? {
                            return Ok((prev, true));
                        }
                        harness_store::attachments::claim_in_tx(tx, &sid_tx, &attachment_ids)?;
                        let enqueued = append_in_tx(
                            tx,
                            &NewEvent {
                                event_id: &evt_id,
                                stream_id: &sid_tx,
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
                            (&evt_id, &body_hash, &display_body_hash),
                        )?;
                        tx.execute(
                            "INSERT INTO message (
                                id, session_id, run_id, role, finalized_seq, body_hash,
                                skeletal_summary, is_pinned, complete, source_event_id
                             ) VALUES (?1, ?2, NULL, 'user', ?3, ?4, ?5, 0, 1, ?6)",
                            (&user_msg_id, &sid_tx, enqueued.seq as i64, &body_hash, &u_summary, &evt_id),
                        )?;
                        // The first user message replaces a placeholder title; only the server decides titles.
                        let prev_title: String =
                            tx.query_row("SELECT title FROM session WHERE id=?1", [&sid_tx], |r| r.get(0))?;
                        let auto_title = if is_placeholder_session_title(&prev_title) {
                            derive_session_title(&auto_title_text)
                        } else {
                            None
                        };
                        let mut final_seq = enqueued.seq;
                        if let Some(title) = auto_title {
                            tx.execute(
                                "UPDATE session SET title=?1, updated_at_ms=?2 WHERE id=?3",
                                (&title, now, &sid_tx),
                            )?;
                            let payload = json!({
                                "session_id": sid_tx,
                                "patch": { "title": title },
                                "revision_reason": "first_user_message",
                            });
                            let changed = NewEvent {
                                event_id: &title_evt_id,
                                stream_id: &sid_tx,
                                kind: "session.changed",
                                at_ms: now,
                                operation_id: None,
                                run_id: None,
                                payload: &payload,
                            };
                            final_seq = append_in_tx(tx, &changed)?.seq;
                        }
                        let acc = json!({
                            "input_id": inp_tx,
                            "seq": final_seq.to_string(),
                            "status": "queued",
                            "effective_at": "next_turn",
                        });
                        let acc_str = serde_json::to_string(&acc)?;
                        insert_dedupe_in_tx(tx, &cmd_clone, enqueued.gseq, &acc_str)?;
                        Ok((acc, false))
                    })
                    .map_err(Error::from)
            })?;

            if !was_replayed {
                let mut request = TurnRequest::new(crate::attachments::plain_text(&blocks))
                    .with_input_id(input_id.clone())
                    .with_content(blocks);
                request.accepted_message_id = Some(accepted_message_id);
                request.override_selector = override_sel;
                let policy = if delivery == "steer" {
                    harness_runtime::InputPolicy::Steer
                } else if request.override_selector.is_none() && attachments.is_empty() {
                    harness_runtime::InputPolicy::Queue
                } else {
                    harness_runtime::InputPolicy::NextTurn
                };
                if let Err(error) = service.schedule_accepted_input(
                    &session_id,
                    handle,
                    request,
                    policy,
                    DeviceId::new(&device.id),
                    skip_prefetch,
                ) {
                    append_observed_event(
                        &service.dispatcher,
                        &session_id,
                        "input.cancelled",
                        None,
                        json!({"input_id":input_id,"reason":error.to_string()}),
                        None,
                        auth::now_ms(),
                    );
                }
            }

            service.registry.agy_mcp.wake_jobs(&session_id);
            Ok(acceptance)
        })
        .await
    }
}
