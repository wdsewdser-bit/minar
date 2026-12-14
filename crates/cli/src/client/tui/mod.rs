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
use std::time::{Duration, Instant};
const EXIT_CONFIRM_WINDOW: Duration = Duration::from_secs(2);
/// Transport/controller shared by the real terminal and TestBackend integration tests.
pub struct Driver {
    rpc: Rpc,
    live_blocks: LiveBlocks,
    pub state: State,
    subscribed: Vec<String>,
    dirty: bool,
    cwd: PathBuf,
    exit_armed: Option<(Option<String>, Instant)>,
    exiting_by_interrupt: bool,
    pending_stop: PendingStop,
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
impl Driver {
    pub async fn connect(url: &str, token: &str, cwd: PathBuf) -> std::result::Result<Self, Error> {
        Self::new(Rpc::connect(url, token).await?, None, Some(cwd)).await
    }
    async fn new(rpc: Rpc, selected: Option<String>, cwd: Option<PathBuf>) -> Result<Self> {
        let mut driver = Self {
            rpc,
            live_blocks: LiveBlocks::default(),
            state: State {
                selected,
                connected: true,
                ..Default::default()
            },
            subscribed: vec![],
            dirty: false,
            cwd: cwd.unwrap_or(std::env::current_dir()?),
            exit_armed: None,
            exiting_by_interrupt: false,
            pending_stop: PendingStop::default(),
        };
        driver.refresh().await?;
        Ok(driver)
    }
    pub async fn refresh(&mut self) -> Result<()> {
        let list = self.rpc.call("session.list", json!({"limit":500})).await?;
        self.state.directory(&list);
        // Keep an explicitly selected archived session if it still exists in the authoritative list.
        let mut ids = self.state.order.clone();
        ids.sort();
        if ids != self.subscribed || !self.state.synced {
            self.rpc
                .call(
                    "event.subscribe",
                    json!({"session_ids":ids,"include_global":true,"mode":"baseline"}),
                )
                .await?;
            self.live_blocks = LiveBlocks::default();
            self.subscribed = ids;
            self.state.synced = false;
        }
        self.dirty = false;
        Ok(())
    }
    pub async fn tick(&mut self) -> Result<()> {
        if self.dirty && self.state.synced {
            self.refresh().await?;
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
        self.dirty = true;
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
    /// A full-text read that fails leaves the preview in place: one unreadable message must
    /// not keep the events after it off the screen.
    async fn hydrate(&mut self, event: &mut Value) {
        let sid = string(event, "stream_id");
        if event["data"]["content_deferred"] == true {
            match full_message(&mut self.rpc, &sid, &event["data"]).await {
                Ok(text) => event["data"]["text"] = json!(text),
                Err(error) => {
                    self.state.notice = format!("Showing a preview; the full message could not be read: {error}")
                }
            }
        }
        if event["data"]["reasoning_deferred"] == true {
            match full_reasoning(&mut self.rpc, &sid, &event["data"]).await {
                Ok(reasoning) => {
                    event["data"]["reasoning"] = json!(reasoning);
                    event["data"]["reasoning_deferred"] = json!(false);
                }
                Err(error) => {
                    self.state.notice = format!("Showing a preview; the full thinking could not be read: {error}")
                }
            }
        }
    }
    pub async fn receive(&mut self) -> Result<()> {
        match self.rpc.events.recv().await {
            Some(notification) => self.apply(notification).await,
            None => self.reconnect().await,
        }
    }
    async fn reconnect(&mut self) -> Result<()> {
        self.state.connected = false;
        let replacement = self.rpc.endpoint().reconnect(async |rpc| {
            Self::new(rpc, self.state.selected.clone(), Some(self.cwd.clone())).await
        }).await?;
        self.rpc = replacement.rpc;
        self.subscribed = replacement.subscribed;
        self.live_blocks = replacement.live_blocks;
        // Rebuild the projection from the baseline, keeping drafts and local UI state.
        self.state.sessions = replacement.state.sessions;
        self.state.order = replacement.state.order;
        self.state.selected = replacement.state.selected;
        self.state.seen.clear();
        self.state.approval_focus = None;
        self.state.synced = false;
        self.state.connected = true;
        self.state.notice = "Reconnected; loading history".into();
        Ok(())
    }
    async fn apply(&mut self, notification: Value) -> Result<()> {
        let params = &notification["params"];
        match notification["method"].as_str().unwrap_or("") {
            "subscription.snapshot" => {
                for mut event in params["timeline"].as_array().cloned().unwrap_or_default() {
                    self.hydrate(&mut event).await;
                    self.state.event(&event);
                }
                for block in params["live_blocks"].as_array().into_iter().flatten() {
                    self.live_blocks.snapshot(block);
                    self.state.live(block);
                }
            }
            "subscription.synced" => {
                self.state.synced = true;
            }
            "event" => {
                let mut event = params.clone();
                self.hydrate(&mut event).await;
                if event["type"] == "message.finalized" {
                    if let Some(id) = event["data"]["message_id"].as_str() {
                        self.live_blocks.retire(id);
                    }
                }
                self.state.event(&event);
                self.dirty = true;
                if let Some((session, run)) = self.pending_stop.on_event(&event) {
                    self.rpc.mutate("turn.interrupt", json!({"session_id":session,"run_id":run})).await?;
                }
            }
            "stream.snapshot" => {
                self.live_blocks.snapshot(params);
                self.state.live(params);
            }
            "stream.delta" => {
                if let Some(block) = self.live_blocks.delta(params) {
                    self.state.live_content(
                        &block.session_id,
                        &block.message_id,
                        &block.text,
                        &block.reasoning,
                    );
                }
            }
            "server.warning" => self.state.notice = "Server warning; inspect daemon logs".into(),
            _ => {}
        }
        Ok(())
    }
    async fn chooser(&mut self, key: KeyCode) -> Result<()> {
        let (field, title, items) = match key {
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
                ["off", "low", "medium", "high", "xhigh", "max"]
                    .iter()
                    .map(|s| (s.to_string(), s.to_string()))
                    .collect(),
            ),
            _ => (
                "baseline_tier",
                "Tier",
                ["low", "med", "high", "xhigh"]
                    .iter()
                    .map(|s| (s.to_string(), s.to_string()))
                    .collect(),
            ),
        };
        self.state.chooser = Some(Choice {
            title: title.into(),
            field: field.into(),
            items,
            selected: 0,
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
            }
            KeyCode::Down if key.modifiers.contains(KeyModifiers::ALT) => {
                self.state.select(1);
                self.exit_armed = None;
            }
            KeyCode::F(1) => {
                self.state.settings = None;
                self.state.help_open = !self.state.help_open;
            }
            KeyCode::F(2) => self.state.show_thinking = !self.state.show_thinking,
            KeyCode::F(3) | KeyCode::F(4) | KeyCode::F(5) => self.chooser(key.code).await?,
            KeyCode::F(6) => {
                self.state.help_open = false;
                let snapshot = super::settings::fetch(&mut self.rpc, super::settings::SettingsSection::All).await;
                self.state.settings = Some(model::SettingsOverlay {
                    section_idx: 0,
                    scroll: 0,
                    snapshot,
                });
            }
            KeyCode::PageUp => self.state.scroll = self.state.scroll.saturating_add(5),
            KeyCode::PageDown => self.state.scroll = self.state.scroll.saturating_sub(5),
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
                    .rfind('\n').map_or(0, |i| i + 1);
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
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    loop {
        terminal.draw(|frame| render::draw(frame, &driver.state))?;
        tokio::select! {
            biased;
            _=tokio::signal::ctrl_c()=>{if driver.interrupt().await?{return Ok(130);}},
            incoming=driver.rpc.events.recv(),if driver.state.connected=>{
                match incoming{Some(value)=>if let Err(error)=driver.apply(value).await{driver.state.notice=error.to_string();},None=>{driver.reconnect().await?;}}
            }
            event=events.next()=>match event{
                Some(Ok(Event::Key(key)))=>match driver.handle_key(key).await{Ok(true)=>return Ok(if driver.exiting_by_interrupt{130}else{0}),Ok(false)=>{},Err(error)=>driver.state.notice=error.to_string()},
                Some(Ok(Event::Resize(_,_)))=>{},
                Some(Ok(Event::Paste(text)))=>driver.state.insert_input(&text),
                Some(Err(error))=>return Err(error.into()),None=>return Ok(0),_=>{}
            },
            _=tick.tick(),if driver.state.connected=>{if let Err(error)=driver.tick().await{driver.state.notice=error.to_string();}}
        }
    }
}
#[cfg(test)]
mod tests;
