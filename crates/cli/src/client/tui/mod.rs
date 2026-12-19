//! Full-screen frontend over the existing CLI auth/bootstrap/RPC library. No runtime or store.
pub mod model;
pub mod render;
use super::*;
use crossterm::{
    event::{
        DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyCode, KeyEvent,
        KeyEventKind, KeyModifiers,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use futures_util::StreamExt;
use model::{Choice, PendingStop, State};
use ratatui::{backend::CrosstermBackend, Terminal};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

const EXIT_CONFIRM_WINDOW: Duration = Duration::from_secs(2);
const DIRECTORY_LIMIT: u64 = 100;
const DIRECTORY_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const HYDRATION_CONCURRENCY: usize = 8;

pub const THINKING_LEVELS: &[&str] = &[
    "off",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "persistent",
];

struct HydrationUpdate {
    generation: u64,
    session_id: String,
    message_id: String,
    role: String,
    content: Option<Result<String>>,
    reasoning: Option<Result<String>>,
}

#[derive(Default)]
struct HydrationTasks(Vec<tokio::task::AbortHandle>);

impl HydrationTasks {
    fn push(&mut self, handle: tokio::task::AbortHandle) {
        self.0.retain(|h| !h.is_finished());
        self.0.push(handle);
    }

    fn abort_all(&mut self) {
        for handle in self.0.drain(..) {
            handle.abort();
        }
    }
}

impl Drop for HydrationTasks {
    fn drop(&mut self) {
        self.abort_all();
    }
}

/// Transport/controller shared by the real terminal and TestBackend integration tests.
pub struct Driver {
    rpc: Rpc,
    live_blocks: LiveBlocks,
    pub state: State,
    subscribed_session: Option<String>,
    subscription_active: bool,
    subscription_key: Option<String>,
    directory_dirty: bool,
    last_directory_refresh: Instant,
    cwd: PathBuf,
    exit_armed: Option<(Option<String>, Instant)>,
    exiting_by_interrupt: bool,
    pending_stop: PendingStop,
    hydration_gen: u64,
    hydration_tx: mpsc::UnboundedSender<HydrationUpdate>,
    hydration_rx: mpsc::UnboundedReceiver<HydrationUpdate>,
    hydration_tasks: HydrationTasks,
    hydration_permits: Arc<Semaphore>,
}

#[derive(Debug, PartialEq)]
enum ApprovalKey {
    Pass,
    Consumed,
    Decide(&'static str),
}

/// Keys reach a pending approval only after Tab focuses its card, so a digit typed into the
/// input as a request arrives is never taken as the answer.
fn approval_key(state: &mut State, code: KeyCode) -> ApprovalKey {
    let Some(pending) = state.current().and_then(|s| s.approvals.keys().next()).cloned() else {
        state.approval_focus = None;
        return ApprovalKey::Pass;
    };
    if state.approval_focus.as_ref() != Some(&pending) {
        state.approval_focus = None;
        if code != KeyCode::Tab {
            return ApprovalKey::Pass;
        }
        state.approval_focus = Some(pending);
        return ApprovalKey::Consumed;
    }
    match code {
        KeyCode::Esc => state.approval_focus = None,
        KeyCode::Char(c) => {
            if let Some(choice) = decision(&c.to_string()) {
                state.approval_focus = None;
                return ApprovalKey::Decide(choice);
            }
        }
        _ => {}
    }
    ApprovalKey::Consumed
}

fn is_directory_event(event: &Value) -> bool {
    matches!(
        event["type"].as_str().unwrap_or(""),
        "session.listed" | "session.deleted" | "session.created" | "session.changed"
    )
}

impl Driver {
    pub async fn connect(url: &str, token: &str, cwd: PathBuf) -> std::result::Result<Self, Error> {
        Self::new(Rpc::connect(url, token).await?, None, Some(cwd)).await
    }

    async fn new(rpc: Rpc, selected: Option<String>, cwd: Option<PathBuf>) -> Result<Self> {
        let (hydration_tx, hydration_rx) = mpsc::unbounded_channel();
        let mut driver = Self {
            rpc,
            live_blocks: LiveBlocks::default(),
            state: State {
                selected,
                connected: true,
                ..Default::default()
            },
            subscribed_session: None,
            subscription_active: false,
            subscription_key: None,
            directory_dirty: false,
            last_directory_refresh: Instant::now(),
            cwd: cwd.unwrap_or(std::env::current_dir()?),
            exit_armed: None,
            exiting_by_interrupt: false,
            pending_stop: PendingStop::default(),
            hydration_gen: 0,
            hydration_tx,
            hydration_rx,
            hydration_tasks: HydrationTasks::default(),
            hydration_permits: Arc::new(Semaphore::new(HYDRATION_CONCURRENCY)),
        };
        driver.refresh().await?;
        Ok(driver)
    }

    fn cancel_hydrations(&mut self) {
        self.hydration_gen = self.hydration_gen.wrapping_add(1);
        self.hydration_tasks.abort_all();
        while self.hydration_rx.try_recv().is_ok() {}
    }

    pub async fn refresh(&mut self) -> Result<()> {
        self.refresh_directory().await?;
        self.sync_subscription().await?;
        Ok(())
    }

    async fn refresh_directory(&mut self) -> Result<()> {
        let list = self
            .rpc
            .call("session.list", json!({"limit": DIRECTORY_LIMIT}))
            .await?;
        self.state.directory(&list);
        self.directory_dirty = false;
        self.last_directory_refresh = Instant::now();
        Ok(())
    }

    /// Subscribe ONLY to the currently selected session (plus the global stream for
    /// directory lifecycle events). Calling `event.subscribe` atomically replaces the
    /// connection's previous subscription, unsubscribing any previously active session.
    async fn sync_subscription(&mut self) -> Result<()> {
        let target = self.state.selected.clone();
        if target == self.subscribed_session && self.subscription_active {
            return Ok(());
        }
        let session_ids: Vec<String> = target.iter().cloned().collect();
        let accepted = self
            .rpc
            .call(
                "event.subscribe",
                json!({
                    "session_ids": session_ids,
                    "include_global": true,
                    "mode": "baseline",
                }),
            )
            .await?;
        self.subscription_key = accepted["subscription_key"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        self.live_blocks = LiveBlocks::default();
        self.subscribed_session = target;
        self.subscription_active = true;
        self.state.synced = false;
        Ok(())
    }

    pub async fn tick(&mut self) -> Result<()> {
        self.drain_hydrations();
        if !self.state.synced {
            return Ok(());
        }
        let periodic_due = self.last_directory_refresh.elapsed() >= DIRECTORY_REFRESH_INTERVAL;
        if self.directory_dirty || periodic_due {
            self.refresh_directory().await?;
        }
        if self.state.selected != self.subscribed_session || !self.subscription_active {
            self.sync_subscription().await?;
        }
        Ok(())
    }

    pub async fn new_session(&mut self) -> Result<String> {
        let path = std::fs::canonicalize(&self.cwd)?;
        let result = self
            .rpc
            .mutate(
                "session.create",
                json!({"workspace_path":path,"title":"TUI"}),
            )
            .await?;
        let id = string(&result, "session_id");
        self.state.switch_selected(Some(id.clone()));
        self.exit_armed = None;
        self.refresh().await?;
        Ok(id)
    }

    pub async fn send(&mut self, text: &str) -> Result<()> {
        if text.trim().is_empty() {
            return Ok(());
        }
        let auto_created = self.state.selected.is_none();
        if auto_created {
            self.new_session().await?;
        }
        let id = self.state.selected.clone().unwrap();
        let summary = match self
            .rpc
            .call("session.get", json!({"session_id":id}))
            .await
        {
            Ok(summary) => summary,
            Err(err) => {
                if auto_created {
                    self.state.input = text.to_owned();
                    self.state.input_cursor = text.len();
                }
                return Err(err);
            }
        };
        let result = match self
            .rpc
            .mutate(
                "turn.send",
                json!({"session_id":id,"expected_seq":summary["view_revision"],"delivery":"queue","content":[{"type":"text","text":text}]}),
            )
            .await
        {
            Ok(result) => result,
            Err(err) => {
                if auto_created {
                    self.state.input = text.to_owned();
                    self.state.input_cursor = text.len();
                }
                return Err(err);
            }
        };
        self.pending_stop.sent(&id, &string(&result, "input_id"));
        self.exit_armed = None;
        self.state.scroll = 0;
        self.state.notice = "Sent / queued (Ctrl+C interrupts selected turn)".into();
        Ok(())
    }

    pub async fn change(&mut self, field: &str, value: &str) -> Result<()> {
        let id = self
            .state
            .selected
            .clone()
            .ok_or_else(|| Error::client("Create/select a session first"))?;
        let summary = self
            .rpc
            .call("session.get", json!({"session_id":id}))
            .await?;
        let mut patch = json!({});
        patch[field] = json!(value);
        self.rpc
            .mutate(
                "session.update",
                json!({"session_id":id,"expected_seq":summary["view_revision"],"patch":patch}),
            )
            .await?;
        self.state.notice = format!("{field}: {value} (applied by server)");
        self.directory_dirty = true;
        Ok(())
    }

    pub async fn approve(&mut self, choice: &str) -> Result<()> {
        let approval = self
            .state
            .current()
            .and_then(|s| s.approvals.values().next())
            .cloned()
            .ok_or_else(|| Error::client("No pending approval"))?;
        super::reply(&mut self.rpc, &approval, choice).await?;
        // Only the authoritative permission.resolved event removes the card on every client.
        self.state.notice = "Approval submitted".into();
        Ok(())
    }

    async fn interrupt(&mut self) -> Result<bool> {
        self.interrupt_at(Instant::now()).await
    }

    async fn interrupt_at(&mut self, now: Instant) -> Result<bool> {
        if let Some((armed_session, at)) = self.exit_armed.as_ref() {
            if armed_session == &self.state.selected
                && now.duration_since(*at) <= EXIT_CONFIRM_WINDOW
            {
                self.exiting_by_interrupt = true;
                return Ok(true);
            }
        }
        self.exit_armed = Some((self.state.selected.clone(), now));
        if let Some(run) = self.state.current().and_then(|s| s.run.clone()) {
            let id = self.state.selected.clone().unwrap();
            self.pending_stop.forget(&id); // Interrupt the current run, not later queued prompts.
            self.rpc
                .mutate("turn.interrupt", json!({"session_id":id,"run_id":run}))
                .await?;
            self.state.notice = "Stopping; Ctrl+C again exits".into();
        } else if self.pending_stop.arm(self.state.selected.as_deref()) {
            self.state.notice = "Ctrl+C again exits; queued input will stop when it starts".into();
        } else {
            self.state.notice = "Nothing is running here; Ctrl+C again exits".into();
        }
        Ok(false)
    }

    /// Synchronous hydration helper kept for direct unit tests; skips already-seen events.
    #[cfg(test)]
    async fn hydrate(&mut self, event: &mut Value) {
        if self.state.is_duplicate_event(event) {
            return;
        }
        let sid = string(event, "stream_id");
        if event["data"]["content_deferred"] == true {
            match full_message(&self.rpc, &sid, &event["data"]).await {
                Ok(text) => event["data"]["text"] = json!(text),
                Err(error) => {
                    self.state.notice =
                        format!("Showing a preview; the full message could not be read: {error}")
                }
            }
        }
        if event["data"]["reasoning_deferred"] == true {
            match full_reasoning(&self.rpc, &sid, &event["data"]).await {
                Ok(reasoning) => {
                    event["data"]["reasoning"] = json!(reasoning);
                    event["data"]["reasoning_deferred"] = json!(false);
                }
                Err(error) => {
                    self.state.notice =
                        format!("Showing a preview; the full thinking could not be read: {error}")
                }
            }
        }
    }

    /// Dispatch deferred message/reasoning hydration onto a background Tokio task so slow
    /// `message.content` pagination never stalls the `rpc.events` loop.
    fn spawn_hydration_if_needed(&mut self, event: &Value) {
        let data = &event["data"];
        let need_content = data["content_deferred"] == true;
        let need_reasoning = data["reasoning_deferred"] == true;
        if !need_content && !need_reasoning {
            return;
        }
        let sid = string(event, "stream_id");
        let message_id = data["message_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or_else(|| data["input_id"].as_str())
            .unwrap_or("")
            .to_owned();
        if sid.is_empty() || sid == "global" || message_id.is_empty() {
            return;
        }
        let role = data["role"]
            .as_str()
            .unwrap_or(if event["type"] == "input.enqueued" {
                "user"
            } else {
                "assistant"
            })
            .to_owned();

        let client = self.rpc.client();
        let tx = self.hydration_tx.clone();
        let permits = self.hydration_permits.clone();
        let generation = self.hydration_gen;

        let handle = tokio::spawn(async move {
            let Ok(_permit) = permits.acquire_owned().await else {
                return;
            };
            let content = if need_content {
                Some(read_message_field_with_client(&client, &sid, &message_id, None).await)
            } else {
                None
            };
            let reasoning = if need_reasoning {
                Some(
                    read_message_field_with_client(&client, &sid, &message_id, Some("reasoning"))
                        .await,
                )
            } else {
                None
            };
            let _ = tx.send(HydrationUpdate {
                generation,
                session_id: sid,
                message_id,
                role,
                content,
                reasoning,
            });
        });
        self.hydration_tasks.push(handle.abort_handle());
    }

    fn apply_hydration(&mut self, update: HydrationUpdate) {
        if update.generation != self.hydration_gen {
            return;
        }
        if let Some(res) = update.content {
            match res {
                Ok(text) => self.state.apply_hydrated_content(
                    &update.session_id,
                    &update.message_id,
                    &update.role,
                    &text,
                ),
                Err(error) => {
                    self.state.notice =
                        format!("Showing a preview; the full message could not be read: {error}")
                }
            }
        }
        if let Some(res) = update.reasoning {
            match res {
                Ok(reasoning) => self.state.apply_hydrated_reasoning(
                    &update.session_id,
                    &update.message_id,
                    &reasoning,
                ),
                Err(error) => {
                    self.state.notice =
                        format!("Showing a preview; the full thinking could not be read: {error}")
                }
            }
        }
    }

    fn drain_hydrations(&mut self) {
        while let Ok(update) = self.hydration_rx.try_recv() {
            self.apply_hydration(update);
        }
    }

    pub async fn receive(&mut self) -> Result<()> {
        self.drain_hydrations();
        tokio::select! {
            biased;
            Some(update) = self.hydration_rx.recv() => {
                self.apply_hydration(update);
                Ok(())
            }
            incoming = self.rpc.events.recv() => match incoming {
                Some(notification) => self.apply(notification).await,
                None => self.reconnect().await,
            },
        }
    }

    async fn reconnect(&mut self) -> Result<()> {
        self.cancel_hydrations();
        self.state.connected = false;
        let replacement = self
            .rpc
            .endpoint()
            .reconnect(async |rpc| {
                Self::new(rpc, self.state.selected.clone(), Some(self.cwd.clone())).await
            })
            .await?;
        self.rpc = replacement.rpc;
        self.subscribed_session = replacement.subscribed_session;
        self.subscription_active = replacement.subscription_active;
        self.subscription_key = replacement.subscription_key;
        self.directory_dirty = replacement.directory_dirty;
        self.last_directory_refresh = replacement.last_directory_refresh;
        self.live_blocks = replacement.live_blocks;
        // Rebuild the projection from the baseline while keeping drafts and local UI state.
        self.state.apply_reconnect(
            replacement.state.sessions,
            replacement.state.order,
            replacement.state.selected,
        );
        Ok(())
    }

    async fn apply(&mut self, notification: Value) -> Result<()> {
        self.drain_hydrations();
        let params = &notification["params"];
        match notification["method"].as_str().unwrap_or("") {
            "subscription.snapshot" => {
                for event in params["timeline"].as_array().into_iter().flatten() {
                    if self.state.is_duplicate_event(event) {
                        continue;
                    }
                    self.state.event(event);
                    self.spawn_hydration_if_needed(event);
                }
                for block in params["live_blocks"].as_array().into_iter().flatten() {
                    self.live_blocks.snapshot(block);
                    self.state.live(block);
                }
            }
            "subscription.synced" => {
                let incoming_key = params["subscription_key"]
                    .as_str()
                    .filter(|s| !s.is_empty());
                if self.subscription_key.is_none()
                    || incoming_key.is_none()
                    || self.subscription_key.as_deref() == incoming_key
                {
                    self.state.synced = true;
                }
            }
            "event" => {
                if self.state.is_duplicate_event(params) {
                    return Ok(());
                }
                if params["type"] == "message.finalized" {
                    if let Some(id) = params["data"]["message_id"].as_str() {
                        self.live_blocks.retire(id);
                    }
                }
                self.state.event(params);
                self.spawn_hydration_if_needed(params);
                if is_directory_event(params) {
                    self.directory_dirty = true;
                }
                if self.state.selected != self.subscribed_session {
                    self.sync_subscription().await?;
                }
                if let Some((session, run)) = self.pending_stop.on_event(params) {
                    self.rpc
                        .mutate("turn.interrupt", json!({"session_id":session,"run_id":run}))
                        .await?;
                }
            }
            "stream.snapshot" => {
                self.live_blocks.snapshot(params);
                self.state.live(params);
            }
            "stream.delta" => {
                if let Some(applied) = self.live_blocks.delta_applied(params) {
                    if !applied.text_replaced && !applied.reasoning_replaced {
                        let text_delta = applied
                            .block
                            .text
                            .get(applied.prev_text_len..)
                            .unwrap_or("");
                        let reasoning_delta = applied
                            .block
                            .reasoning
                            .get(applied.prev_reasoning_len..)
                            .unwrap_or("");
                        self.state.live_delta(
                            &applied.block.session_id,
                            &applied.block.message_id,
                            applied.prev_text_len,
                            text_delta,
                            &applied.block.text,
                            applied.prev_reasoning_len,
                            reasoning_delta,
                            &applied.block.reasoning,
                        );
                    } else {
                        self.state.live_content(
                            &applied.block.session_id,
                            &applied.block.message_id,
                            &applied.block.text,
                            &applied.block.reasoning,
                        );
                    }
                }
            }
            "server.warning" => self.state.notice = "Server warning; inspect daemon logs".into(),
            _ => {}
        }
        Ok(())
    }

    async fn chooser(&mut self, key: KeyCode) -> Result<()> {
        let (field, title, items): (&str, &str, Vec<(String, String)>) = match key {
            KeyCode::F(3) => {
                let list = self.rpc.call("model.list", json!({})).await?;
                (
                    "explicit_model",
                    "Model",
                    list["items"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|m| {
                            let id =
                                format!("{}/{}", string(m, "provider_id"), string(m, "model_id"));
                            (id.clone(), id)
                        })
                        .collect(),
                )
            }
            KeyCode::F(4) => (
                "thinking",
                "Thinking",
                THINKING_LEVELS
                    .iter()
                    .map(|s| ((*s).to_owned(), (*s).to_owned()))
                    .collect(),
            ),
            _ => (
                "baseline_tier",
                "Tier",
                ["low", "med", "high", "xhigh"]
                    .iter()
                    .map(|s| ((*s).to_owned(), (*s).to_owned()))
                    .collect(),
            ),
        };
        let selected = self
            .state
            .current()
            .and_then(|session| {
                let cur = match field {
                    "thinking" => session.thinking.as_str(),
                    "baseline_tier" => session.tier.as_str(),
                    "explicit_model" => session.model.as_str(),
                    _ => "",
                };
                if cur.is_empty() {
                    return None;
                }
                items.iter().position(|(_, v)| {
                    v == cur
                        || (field == "explicit_model"
                            && v.rsplit_once('/').is_some_and(|(_, m)| m == cur))
                })
            })
            .unwrap_or(0);
        self.state.chooser = Some(Choice {
            title: title.into(),
            field: field.into(),
            items,
            selected,
        });
        Ok(())
    }

    pub async fn handle_key(&mut self, key: KeyEvent) -> Result<bool> {
        if key.kind == KeyEventKind::Release {
            return Ok(false);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            if key.kind == KeyEventKind::Repeat {
                return Ok(false);
            }
            return self.interrupt().await;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('q') {
            return Ok(true);
        }
        if self.state.chooser.is_some() {
            let choice = self.state.chooser.as_mut().unwrap();
            match key.code {
                KeyCode::Esc => self.state.chooser = None,
                KeyCode::Up => choice.selected = choice.selected.saturating_sub(1),
                KeyCode::Down => {
                    choice.selected =
                        (choice.selected + 1).min(choice.items.len().saturating_sub(1))
                }
                KeyCode::F(4) if choice.field == "thinking" && !choice.items.is_empty() => {
                    choice.selected = (choice.selected + 1) % choice.items.len();
                }
                KeyCode::F(5) if choice.field == "baseline_tier" && !choice.items.is_empty() => {
                    choice.selected = (choice.selected + 1) % choice.items.len();
                }
                KeyCode::Enter => {
                    let choice = self.state.chooser.take().unwrap();
                    if let Some((_, value)) = choice.items.get(choice.selected) {
                        self.change(&choice.field, value).await?;
                    }
                }
                _ => {}
            }
            return Ok(false);
        }
        match approval_key(&mut self.state, key.code) {
            ApprovalKey::Decide(choice) => {
                self.approve(choice).await?;
                return Ok(false);
            }
            ApprovalKey::Consumed => return Ok(false),
            ApprovalKey::Pass => {}
        }
        if self.state.help_open {
            match key.code {
                KeyCode::Esc | KeyCode::F(1) => self.state.help_open = false,
                _ => {}
            }
            return Ok(false);
        }
        if let Some(overlay) = self.state.settings.as_mut() {
            match key.code {
                KeyCode::Esc | KeyCode::F(6) => self.state.settings = None,
                KeyCode::Left | KeyCode::BackTab => overlay.prev_section(),
                KeyCode::Right | KeyCode::Tab => overlay.next_section(),
                KeyCode::Up => overlay.scroll = overlay.scroll.saturating_sub(1),
                KeyCode::Down => overlay.scroll_down(1),
                KeyCode::PageUp => overlay.scroll = overlay.scroll.saturating_sub(8),
                KeyCode::PageDown => overlay.scroll_down(8),
                _ => {}
            }
            return Ok(false);
        }
        match key.code {
            KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.new_session().await?;
            }
            KeyCode::Up if key.modifiers.contains(KeyModifiers::ALT) => {
                self.state.select(-1);
                self.exit_armed = None;
                self.sync_subscription().await?;
            }
            KeyCode::Down if key.modifiers.contains(KeyModifiers::ALT) => {
                self.state.select(1);
                self.exit_armed = None;
                self.sync_subscription().await?;
            }
            KeyCode::F(1) => {
                self.state.settings = None;
                self.state.help_open = !self.state.help_open;
            }
            KeyCode::F(2) => self.state.show_thinking = !self.state.show_thinking,
            KeyCode::F(3) | KeyCode::F(4) | KeyCode::F(5) => self.chooser(key.code).await?,
            KeyCode::F(6) => {
                self.state.help_open = false;
                let snapshot =
                    super::settings::fetch(&self.rpc, super::settings::SettingsSection::All).await;
                self.state.settings = Some(model::SettingsOverlay {
                    section_idx: 0,
                    scroll: 0,
                    snapshot,
                });
            }
            KeyCode::PageUp => self.state.scroll_up(5),
            KeyCode::PageDown => self.state.scroll_down(5),
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.state.insert_input("\n")
            }
            KeyCode::Enter => {
                let text = self.state.input.clone();
                self.send(&text).await?;
                self.state.clear_input();
            }
            KeyCode::Left => self.state.move_input_left(),
            KeyCode::Right => self.state.move_input_right(),
            KeyCode::Home => {
                self.state.input_cursor = self.state.input[..self.state.input_cursor]
                    .rfind('\n')
                    .map_or(0, |i| i + 1);
            }
            KeyCode::End => {
                let tail = &self.state.input[self.state.input_cursor..];
                self.state.input_cursor += tail.find('\n').unwrap_or(tail.len());
            }
            KeyCode::Delete => self.state.delete_input(),
            KeyCode::Backspace => self.state.backspace_input(),
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.state.insert_input(c.encode_utf8(&mut [0; 4]))
            }
            _ => {}
        }
        Ok(false)
    }
}

struct Screen;
impl Drop for Screen {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            std::io::stdout(),
            LeaveAlternateScreen,
            DisableBracketedPaste,
            crossterm::cursor::Show
        );
    }
}

pub(super) async fn terminal(
    rpc: Rpc,
    selected: Option<String>,
    new: bool,
    cwd: Option<PathBuf>,
) -> Result<i32> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(Error::usage(
            "TUI requires an interactive terminal; use harness chat/run for pipes",
        ));
    }
    let mut driver = Driver::new(rpc, selected, cwd).await?;
    if new || driver.state.selected.is_none() {
        driver.new_session().await?;
    }
    enable_raw_mode()?;
    let _screen = Screen;
    execute!(
        std::io::stdout(),
        EnterAlternateScreen,
        EnableBracketedPaste,
        crossterm::cursor::Hide
    )?;
    let mut terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        terminal.draw(|frame| render::draw(frame, &driver.state))?;
        tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => {
                if driver.interrupt().await? {
                    return Ok(130);
                }
            }
            Some(update) = driver.hydration_rx.recv() => {
                driver.apply_hydration(update);
            }
            incoming = driver.rpc.events.recv(), if driver.state.connected => {
                match incoming {
                    Some(value) => {
                        if let Err(error) = driver.apply(value).await {
                            driver.state.notice = error.to_string();
                        }
                    }
                    None => {
                        driver.reconnect().await?;
                    }
                }
            }
            event = events.next() => match event {
                Some(Ok(Event::Key(key))) => match driver.handle_key(key).await {
                    Ok(true) => return Ok(if driver.exiting_by_interrupt { 130 } else { 0 }),
                    Ok(false) => {}
                    Err(error) => driver.state.notice = error.to_string(),
                },
                Some(Ok(Event::Resize(_, _))) => {}
                Some(Ok(Event::Paste(text))) => driver.state.insert_input(&text),
                Some(Err(error)) => return Err(error.into()),
                None => return Ok(0),
                _ => {}
            },
            _ = tick.tick(), if driver.state.connected => {
                if let Err(error) = driver.tick().await {
                    driver.state.notice = error.to_string();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
