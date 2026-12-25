//! The switch itself: the boundary where it may happen, the packet for the next window, and the commit.

use super::*;

pub(super) const SWITCH: &str = "context.bridge_handoff";
/// A native API channel opened a fresh window inside a run.
pub(super) const API_WINDOW: &str = "context.api_window";

#[derive(Clone)]
pub(super) struct Pending {
    pub(super) token: String,
    pub(super) epoch: String,
    pub(super) old: String,
    pub(super) forced: bool,
    pub(super) resume: bool,
    pub(super) tokens: u64,
    pub(super) first_sdk_request: Option<BridgeFirstRequestMetrics>,
}

pub(super) fn unsafe_boundary_reason(reg: &SessionMcpRegistration) -> Option<String> {
    if reg.turn_cancel.lock().expect("turn_cancel").is_cancelled() {
        return Some("the run was cancelled".into());
    }
    if reg.activity.is_active() {
        return Some("a foreground tool call is still active".into());
    }
    reg.tool_runner.window_handoff_block_reason()
}

impl WindowTurn {
    /// The end of one complete tool batch on a native API window.
    pub(in crate::agy_mcp) async fn boundary(
        &self,
        reg: &SessionMcpRegistration,
        boundary: &WindowBoundary,
    ) -> WindowVerdict {
        let mut state = self.state.lock().await;
        state.window.tokens = boundary.input_tokens;
        if state.window.requests == 0 && boundary.input_tokens > 0 {
            state.window.opening_tokens = Some(boundary.input_tokens);
        }
        state.window.requests = state.window.requests.saturating_add(1);
        state.high_context_hint_sent = false;
        // A request belongs to one tool batch.
        let requested = std::mem::take(&mut state.requested);
        let ledger_failed = std::mem::take(&mut state.batch_ledger_failed);
        state.model_requested = false;
        if boundary.hard {
            return WindowVerdict::Switch;
        }
        let mut notice = None;
        if requested && ledger_failed {
            notice = Some(LEDGER_BATCH_FAILED.to_owned());
        } else if requested {
            let reason = boundary
                .blocked
                .clone()
                .or_else(|| unsafe_boundary_reason(reg))
                .or_else(|| self.voluntary(&state.window, true).unwrap_or_else(Some));
            match reason {
                None => return WindowVerdict::Switch,
                Some(reason) => {
                    notice = self
                        .reject_at_boundary(&state.window.native, &reason)
                        .ok()
                        .and_then(|v| v["switch_rejected"].as_str().map(str::to_owned))
                }
            }
        }
        if boundary.forced || state.window.force_asked {
            if !state.window.force_asked && !self.fresh(&state.window.native).unwrap_or(false) {
                state.window.force_asked = true;
                return WindowVerdict::Stay(Some(NEED_LEDGER.to_owned()));
            }
            return WindowVerdict::Switch;
        }
        WindowVerdict::Stay(notice)
    }

    /// Open the next window's state and build its first message from the same sources as Claude's.
    pub(in crate::agy_mcp) async fn switched(
        &self,
        reg: &SessionMcpRegistration,
        retained: &[(String, Value)],
    ) -> String {
        let mut state = self.state.lock().await;
        let old = state.window.native.clone();
        let rollovers = state.rollovers.saturating_add(1);
        let native = format!("{}#{}", self.run, auth::random_secret().unwrap_or_else(|_| rollovers.to_string()));
        if let Err(error) = self.event(API_WINDOW, json!({"native":old,"new_native_session":native})) {
            eprintln!("could not record the native window switch: {error}");
        }
        *state = State {
            rollovers,
            degraded: state.degraded,
            window: Window { native, run: self.run.clone(), ..Window::default() },
            ..State::default()
        };
        drop(state);
        match self.handoff_prompt(reg, retained).await {
            Ok(prompt) => prompt,
            Err(error) => {
                eprintln!("native handoff prompt unavailable: {error}");
                format!("[Harness context handoff: continue the current task]\nRead ledger_read before continuing.{HANDOFF_NEXT}")
            }
        }
    }

    pub(super) async fn handoff_prompt(
        &self,
        reg: &SessionMcpRegistration,
        retained: &[(String, Value)],
    ) -> Result<String, String> {
        let entries = self.entries(None)?;
        let workspace = reg.workspace_root.clone();
        let snapshot = entries.clone();
        let snippets =
            tokio::task::spawn_blocking(move || snippets(&workspace, &snapshot)).await.map_err(|e| e.to_string())?;
        let progress_seq = entries
            .first()
            .filter(|entry| entry["status"] == "in_progress")
            .and_then(|entry| entry["progress_seq"].as_u64());
        let mut actions = self.recent_actions(&self.run, progress_seq)?;
        // Calls still present as retained messages are not sent twice.
        if let Some(actions) = actions.as_array_mut() {
            actions.retain(|action| {
                !retained.iter().any(|(name, input)| {
                    action["name"] == name.as_str()
                        && action["input"].as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()).as_ref()
                            == Some(input)
                })
            });
        }
        let mut standing = standing_text(&entries);
        if !standing.is_empty()
            && retained.iter().any(|(name, input)| {
                name.ends_with("ledger_append") && input["standing"].as_str() == Some(standing.as_str())
            })
        {
            standing = "(the standing field of your ledger_append call above)".into();
        }
        let entries: Vec<Value> = entries
            .into_iter()
            .map(|mut e| {
                if let Some(o) = e.as_object_mut() {
                    o.remove("standing");
                }
                e
            })
            .collect();
        // Mistake notes already travel in the system memory tower.
        let ledger = self.handoff_ledger(entries, false)?;
        Ok(prepare_prompt_with_standing(
            [
                "(the request kept in the messages above)",
                "(carried in the system memory tower)",
                &ledger,
                &snippets,
                &actions.to_string(),
            ],
            &standing,
            None,
            1,
        )
        .0)
    }

    /// 没有换窗，并说明原因（不放编号或数字，服务端按错误文字归类）。
    /// No switch, and why. Keep ids and counts out: the host classifies errors by their text.
    pub(super) fn declined(reason: &str) -> Value {
        json!({"switch":false,"reason":reason})
    }

    pub(super) fn reject_at_boundary(&self, native: &str, reason: &str) -> Result<Value, String> {
        let message = format!("Context switch cancelled at the tool boundary: {reason}. Continue in this window; request a switch again only when ready.");
        self.event("context.bridge_handoff_cancelled", json!({"native":native,"message":message}))?;
        Ok(json!({"switch":false,"switch_rejected":message}))
    }

    pub(super) async fn prepare(&self, reg: &SessionMcpRegistration, args: &Value) -> Result<Value, String> {
        let automatic = args["op"] == "prepare_auto";
        let old = if automatic {
            &self.after_turn.as_ref().ok_or("No authorized automatic handoff")?.native
        } else {
            required(args, "native", 100)?
        };
        let resume = args["op"] == "prepare_resume";
        // The provider's safety classifier rejected the old window's context: switch unconditionally,
        // skipping the budget, level and ledger-freshness gates (the old window can no longer be used).
        let safety = args["op"] == "prepare_safety";
        let mut state = self.state.lock().await;
        if safety {
            if state.pending.is_some() {
                return Ok(Self::declined("another window switch is already in progress"));
            }
            if state.window.native != old {
                state.window = Window { native: old.into(), ..Window::default() };
            }
            self.persist(&state.window)?;
        }
        if resume {
            // A resumed child can carry an old window already past the force line (its budget ran out,
            // the limit was lowered, or it predates rollover). Switch before the first request so that
            // context is not written to the cache again in full.
            // Without budget left the run continues in the old window; this is not an exhaustion stop.
            if self.rollover_budget.is_none_or(|limit| state.rollovers >= limit) || state.pending.is_some() {
                return Ok(json!({"switch":false}));
            }
            let recorded = if state.window.native == old { state.window.tokens } else { self.last_context_tokens()? };
            let tokens = if recorded > 0 { recorded } else { args["tokens"].as_u64().unwrap_or(0) };
            if self.level(tokens) < 3 {
                return Ok(json!({"switch":false}));
            }
            if state.window.native != old {
                state.window = Window { native: old.into(), ..Window::default() };
            }
            state.window.tokens = tokens;
            self.persist(&state.window)?;
        }
        if state.window.native != old || state.pending.is_some() {
            return Ok(Self::declined(if state.pending.is_some() {
                "another window switch is already in progress"
            } else {
                "the request came from a window that is no longer current"
            }));
        }
        // A request belongs to one tool batch. Don't silently switch on a later batch.
        let explicit = !automatic && !resume && !safety && std::mem::take(&mut state.requested);
        let ledger_rejected = explicit && state.batch_ledger_failed;
        if explicit {
            state.model_requested = false;
        }
        if let Some(reason) = unsafe_boundary_reason(reg) {
            if explicit && !ledger_rejected {
                return self.reject_at_boundary(old, &reason);
            }
            return Ok(if ledger_rejected {
                json!({"switch":false,"ledger_rejected":LEDGER_BATCH_FAILED})
            } else {
                Self::declined(&reason)
            });
        }
        if automatic
            && (!self
                .store
                .read_with(|db| {
                    let wake = self.after_turn.as_ref().expect("automatic wake");
                    Ok(db.query_row(AUTO_WAKE_VALID, wake.guard_params(&self.session, Some(&self.run)), |row| {
                        row.get::<_, bool>(0)
                    })?)
                })
                .map_err(|e| e.to_string())?)
        {
            return Ok(Self::declined("a new message arrived, or the session changed after the last turn"));
        }
        let hard = !automatic && !resume && !safety && state.window.tokens >= self.limit;
        if hard && state.failed_hard_native.as_deref() == Some(old) {
            return Ok(json!({"switch":false}));
        }
        let level = self.level(state.window.tokens);
        let rejected = if explicit && !ledger_rejected { self.voluntary(&state.window, true)? } else { None };
        let requested = automatic || (explicit && !ledger_rejected && rejected.is_none());
        if let Some(limit) = self.rollover_budget.filter(|_| !safety) {
            if self.child_must_stop(&state) {
                if level == 3 {
                    // 停滞判定前先给一次记账机会 / Let a stalled window record its progress before judging it.
                    if state.rollovers < limit && !state.window.force_asked && !self.fresh(old)? {
                        state.window.force_asked = true;
                        self.persist(&state.window)?;
                        return Ok(json!({"switch":false,"need_ledger":true}));
                    }
                    self.exhausted_rollovers.store(state.rollovers, Ordering::Relaxed);
                    if !self.budget_exhausted.swap(true, Ordering::Relaxed) {
                        if let Err(error) = self.event(
                            "context.bridge_handoff_budget_exhausted",
                            json!({
                                "native": old, "request": state.window.request, "input_tokens": state.window.tokens,
                                "rollovers": state.rollovers, "max_rollovers": limit,
                            }),
                        ) {
                            eprintln!("could not record Claude rollover budget exhaustion: {error}");
                        }
                    }
                    return Ok(json!({"switch":false,"budget_exhausted":true}));
                }
                return Ok(json!({"switch":false}));
            }
        }
        let forced = hard || resume || safety;
        if ledger_rejected && !forced {
            return Ok(json!({"switch":false,"ledger_rejected":LEDGER_BATCH_FAILED}));
        }
        if let Some(reason) = rejected.filter(|_| !forced) {
            return self.reject_at_boundary(old, &reason);
        }
        if !forced && !requested && level == 3 && !state.window.force_asked && !self.fresh(old)? {
            state.window.force_asked = true;
            self.persist(&state.window)?;
            return Ok(json!({"switch":false,"need_ledger":true}));
        }
        // Only act at a fresh authorized checkpoint. A cost switch is voluntary:
        // never spend a child's finite rollover budget or replay a failed attempt.
        let economic = !forced && !requested;
        if economic && !economic_handoff_enabled() {
            return Ok(json!({"switch":false}));
        }
        if economic
            && (self.rollover_budget.is_some()
                || state.batch_ledger_failed
                || state.failed_requested_native.is_some()
                || state.failed_hard_native.is_some()
                || !cheaper_to_rebuild(state.window.tokens, "")
                || self.voluntary(&state.window, false)?.is_some())
        {
            return Ok(json!({"switch":false}));
        }
        let actor = reg.actor.as_ref().and_then(|actor| actor.upgrade()).ok_or("No session actor")?;
        let preview = actor.bridge_handoff(self.run.clone(), None, None).await.map_err(|e| e.to_string())?;
        let entries = self.entries(None)?;
        if economic
            && !entries
                .iter()
                .any(|e| e["status"] == "in_progress" && e["next_step"].as_str().is_some_and(|s| !s.trim().is_empty()))
        {
            return Ok(json!({"switch":false}));
        }
        let workspace = reg.workspace_root.clone();
        let snapshot = entries.clone();
        let snippets =
            tokio::task::spawn_blocking(move || snippets(&workspace, &snapshot)).await.map_err(|e| e.to_string())?;
        let run = self.after_turn.as_ref().filter(|_| automatic).map_or(&self.run, |wake| &wake.origin_run);
        // One opt-in excerpt at most, from the newest active task. A
        // reference is never a command and must not cause work at handoff.
        let progress_seq = entries
            .first()
            .filter(|entry| entry["status"] == "in_progress")
            .and_then(|entry| entry["progress_seq"].as_u64());
        let actions = self.recent_actions(run, progress_seq)?;
        let token = auth::random_secret().map_err(|e| e.to_string())?;
        let epoch = required(&preview, "epoch_id", 120)?.to_owned();
        let original = if automatic { AUTO_WAKE_PROMPT } else { preview["user_request"].as_str().unwrap_or("") };
        // A resumed child is receiving a new instruction, not a repeat. For an
        // ordinary continuation link to the exact accepted input (not a later steer).
        let input_seq = if resume || automatic {
            None
        } else {
            self.store
                .read_with(|db| {
                    Ok(db.query_row(
                        "SELECT MAX(i.seq) FROM event r JOIN json_each(r.payload_json,'$.input_ids') a
                 JOIN event i ON i.stream_id=r.stream_id AND i.seq<r.seq AND i.type='input.enqueued'
                    AND json_extract(i.payload_json,'$.input_id')=a.value
                 JOIN message m ON m.session_id=i.stream_id AND m.source_event_id=i.event_id
                 WHERE r.stream_id=?1 AND r.run_id=?2 AND r.type='run.started'",
                        (&self.session, run),
                        |r| r.get::<_, Option<u64>>(0),
                    )?)
                })
                .map_err(|e| e.to_string())?
        };
        let request = continuation_request(original, input_seq);
        let include_images = resume
            || (!automatic
                && (entries.is_empty()
                    || entries.iter().any(|e| {
                        let step = e["next_step"].as_str().unwrap_or_default().to_lowercase();
                        matches!(e["status"].as_str(), Some("in_progress" | "blocked"))
                            && ["image", "screenshot", "photo", "图片", "截图", "图像", "附图", "看图"]
                                .iter()
                                .any(|word| step.contains(word))
                    })));
        let tower = dedupe_tower(preview["tower"].as_str().unwrap_or(""));
        let standing = standing_text(&entries);
        let entries: Vec<Value> = entries
            .into_iter()
            .map(|mut e| {
                if let Some(o) = e.as_object_mut() {
                    o.remove("standing");
                }
                e
            })
            .collect();
        let ledger = self.handoff_ledger(entries, self.mistake_trial() && !automatic && !resume)?;
        let actions = actions.to_string();
        // The old window may have no ledger at all, so carry the public history too.
        let history = resume
            .then(|| crate::runtime_bridge::build_child_history_fallback_summary(&self.store, &self.session, &[]));
        let switch_mode = if automatic {
            2
        } else if resume {
            3
        } else if forced {
            1
        } else {
            0
        };
        let (prompt, first_sdk_request) = prepare_prompt_with_standing(
            [&request, &tower, &ledger, &snippets, &actions],
            &standing,
            history.as_deref(),
            switch_mode,
        );
        if economic && !cheaper_to_rebuild(state.window.tokens, &prompt) {
            return Ok(json!({"switch":false}));
        }
        // The old native result is already closed at this SDK boundary. Keep its reference
        // durable if the host exits before the candidate's atomic activation.
        let key = format!("provider_resume:{}:{}", self.backend, self.session);
        let value = json!({"native_ref":old}).to_string();
        self.store.write_with(move |tx,_| {
            tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json
                WHERE json_extract(meta.value_json,'$.native_ref') IS NOT json_extract(excluded.value_json,'$.native_ref')",(key,value))?;
            Ok(())
        }).map_err(|e|e.to_string())?;
        if economic {
            self.event(
                "context.economic_handoff",
                json!({"reason":"cheaper_to_rebuild",
                "window_tokens":state.window.tokens,"prompt_tokens":harness_context::estimate_tokens(&prompt)}),
            )?;
        }
        if explicit && requested {
            state.model_requested = true;
        }
        state.pending = Some(Pending {
            token: token.clone(),
            epoch,
            old: old.into(),
            forced,
            resume,
            tokens: state.window.tokens,
            first_sdk_request,
        });
        state.requested = false;
        Ok(
            json!({"switch":true,"token":token,"prompt":prompt,"include_images":include_images,"limit_tokens":self.limit,"old":old}),
        )
    }

    pub(super) async fn commit(&self, reg: &SessionMcpRegistration, args: &Value) -> Result<Value, String> {
        let token = required(args, "token", 120)?;
        let new = required(args, "native", 100)?;
        let mut state = self.state.lock().await;
        // Retrying the same private request after losing its HTTP response is safe.
        if self.store.read_with(|c| Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND run_id=?2 AND type=?3 AND json_extract(payload_json,'$.request_id')=?4 AND json_extract(payload_json,'$.new_native_session')=?5)",
            (&self.session,&self.run,SWITCH,token,new),|r|r.get::<_,bool>(0))?)).map_err(|e|e.to_string())? { return Ok(json!({"committed":true})); }
        let pending = state
            .pending
            .as_ref()
            .filter(|p| p.token == token && p.old != new)
            .cloned()
            .ok_or("No matching candidate")?;
        if let Some(reason) = unsafe_boundary_reason(reg) {
            return Err(format!("Cannot commit window switch at unsafe boundary: {reason}"));
        }
        if let Some(wake) = &self.after_turn {
            if pending.old == wake.native
                && (!self
                    .store
                    .read_with(|db| {
                        Ok(db.query_row(AUTO_WAKE_VALID, wake.guard_params(&self.session, Some(&self.run)), |row| {
                            row.get::<_, bool>(0)
                        })?)
                    })
                    .map_err(|e| e.to_string())?)
            {
                return Err("Automatic handoff is no longer safe".into());
            }
        }
        let migration = NativeHandoffCommit {
            backend_kind: self.backend.clone(),
            run_id: self.run.clone(),
            old_ref: pending.old,
            new_ref: new.into(),
            token: token.into(),
            input_tokens: pending.tokens,
            forced: pending.forced,
            system_prompt: args["system_prompt"].as_str().map(str::to_owned),
            first_sdk_request: confirm_first_sdk_request(pending.first_sdk_request, &args["first_sdk_request"]),
        };
        reg.actor
            .as_ref()
            .and_then(|actor| actor.upgrade())
            .ok_or("No session actor")?
            .bridge_handoff(self.run.clone(), Some(pending.epoch), Some(migration))
            .await
            .map_err(|e| e.to_string())?;
        // Carry only run-level counters. Request, observed, terminal, hint and retry
        // flags belong to the previous native window, not to the rest of the run.
        let stalled = if pending.resume || state.window.progressed { 0 } else { state.window.stalled + 1 };
        *state = State {
            rollovers: state.rollovers.saturating_add(1),
            degraded: state.degraded,
            window: Window { native: new.into(), run: self.run.clone(), stalled, ..Window::default() },
            ..State::default()
        };
        if self.rollover_budget.is_some() {
            self.persist(&state.window)?;
        }
        Ok(json!({"committed":true}))
    }

    pub(super) async fn control(&self, reg: &SessionMcpRegistration, args: Value) -> Result<Value, String> {
        match args["op"].as_str() {
            Some("observe") => self.observe(&args).await,
            Some("prepare" | "prepare_auto" | "prepare_resume" | "prepare_safety") => self.prepare(reg, &args).await,
            Some("commit") => self.commit(reg, &args).await,
            Some("complete") => {
                self.state.lock().await.terminal_normal = args["normal"] == true;
                Ok(json!({"ok":true}))
            }
            Some("failed") => {
                let mut state = self.state.lock().await;
                let pending = state.pending.take();
                let old = pending.as_ref().map(|p| p.old.clone()).unwrap_or_else(|| state.window.native.clone());
                let reason = pending.map(|p| {
                    if p.forced {
                        state.failed_hard_native = Some(old.clone());
                        "force"
                    } else {
                        state.failed_requested_native = Some(old.clone());
                        "requested"
                    }
                });
                state.requested = false;
                state.model_requested = false;
                self.event(
                    "context.bridge_handoff_failed",
                    json!({"native":old,"message":args["message"],"code":args["code"],
                    "reason":reason,"continuing_old_window":args["continuing_old_window"]}),
                )?;
                Ok(json!({"ok":true}))
            }
            Some("degraded") => {
                self.state.lock().await.degraded = true;
                self.event(
                    "context.bridge_handoff_mode",
                    json!({"enabled":false,"transport":"cli","message":"Claude CLI 降级：本回合未启用回合内换窗。"}),
                )?;
                Ok(json!({"ok":true}))
            }
            Some("enabled") => {
                self.event("context.bridge_handoff_mode", json!({"enabled":true,"transport":"sdk"}))?;
                Ok(json!({"ok":true}))
            }
            _ => Err("Unsupported window operation".into()),
        }
    }
}

pub(crate) async fn handle(
    State(inner): axum::extract::State<Arc<AgyMcpInner>>,
    headers: HeaderMap,
    Json(args): Json<Value>,
) -> McpHttpReply {
    let reg = match authorized_session(&inner, &headers) {
        Ok(reg) => reg,
        Err(res) => return res,
    };
    let nonce = headers.get("x-harness-window-nonce").and_then(|h| h.to_str().ok());
    let Some(turn) = reg.window.as_ref().filter(|turn| !turn.is_automatic() && Some(turn.nonce.as_str()) == nonce)
    else {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error":"Invalid window control token"})));
    };
    match turn.control(&reg, args).await {
        Ok(v) => (StatusCode::OK, Json(v)),
        Err(error) => (StatusCode::CONFLICT, Json(json!({"error":error}))),
    }
}
