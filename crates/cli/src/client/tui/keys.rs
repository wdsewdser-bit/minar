//! What the keys do. The box on top takes them first: a list, a permission, the help, the settings.

use super::{
    model::{Choice, SettingsOverlay, State},
    Driver,
};
use crate::client::{
    approval::decision,
    settings::{self, SettingsSection},
    string, Result,
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde_json::json;

const THINKING_LEVELS: [&str; 7] = ["off", "low", "medium", "high", "xhigh", "max", "persistent"];
const SESSION: &str = "session";
const TIERS: [&str; 4] = ["low", "med", "high", "xhigh"];

#[derive(Debug, PartialEq)]
pub(super) enum ApprovalKey {
    Pass,
    Consumed,
    Decide(&'static str),
}

/// Keys reach a pending approval only after Tab focuses its card, so a digit typed into the
/// input as a request arrives is never taken as the answer.
pub(super) fn approval_key(state: &mut State, code: KeyCode) -> ApprovalKey {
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
        state.box_scroll = 0;
        return ApprovalKey::Consumed;
    }
    match code {
        KeyCode::Esc => state.approval_focus = None,
        KeyCode::Up => state.scroll_box(-1),
        KeyCode::Down => state.scroll_box(1),
        KeyCode::PageUp => state.scroll_box(-8),
        KeyCode::PageDown => state.scroll_box(8),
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
    /// Takes one key. Returns whether it ends the client.
    pub async fn handle_key(&mut self, key: KeyEvent) -> Result<bool> {
        if key.kind == KeyEventKind::Release {
            return Ok(false);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                // A key that is held down is one press.
                KeyCode::Char('c') if key.kind == KeyEventKind::Repeat => return Ok(false),
                KeyCode::Char('c') => return self.interrupt().await,
                KeyCode::Char('q') => return Ok(true),
                _ => {}
            }
        }
        // The box on top has the keys.
        if self.state.chooser.is_some() {
            self.chooser_key(key).await?;
        } else if self.state.help_open {
            self.help_key(key.code);
        } else if self.state.settings.is_some() {
            self.settings_key(key.code);
        } else {
            match approval_key(&mut self.state, key.code) {
                ApprovalKey::Decide(choice) => self.approve(choice).await?,
                ApprovalKey::Consumed => {}
                ApprovalKey::Pass => self.conversation_key(key).await?,
            }
        }
        Ok(false)
    }

    fn help_key(&mut self, key: KeyCode) {
        match key {
            KeyCode::Esc | KeyCode::F(1) => self.state.help_open = false,
            KeyCode::Up => self.state.scroll_box(-1),
            KeyCode::Down => self.state.scroll_box(1),
            KeyCode::PageUp => self.state.scroll_box(-8),
            KeyCode::PageDown => self.state.scroll_box(8),
            _ => {}
        }
    }

    async fn conversation_key(&mut self, key: KeyEvent) -> Result<()> {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('n') if control => {
                self.new_session().await?;
            }
            KeyCode::Up if alt => self.select(-1).await?,
            KeyCode::Down if alt => self.select(1).await?,
            KeyCode::F(1) => {
                self.state.box_scroll = 0;
                self.state.help_open = true;
            }
            KeyCode::F(2) => self.state.show_thinking = !self.state.show_thinking,
            KeyCode::F(3..=5 | 7) => self.open_chooser(key.code).await?,
            KeyCode::F(6) => {
                let snapshot = settings::fetch(&self.rpc, SettingsSection::All).await;
                self.state.box_scroll = 0;
                self.state.settings = Some(SettingsOverlay { section_idx: 0, snapshot });
            }
            KeyCode::PageUp => self.state.scroll_up(self.state.page()),
            KeyCode::PageDown => self.state.scroll_down(self.state.page()),
            // Most terminals on Linux and macOS send a plain Enter for Shift+Enter.
            KeyCode::Enter if alt || key.modifiers.contains(KeyModifiers::SHIFT) => self.state.insert_input("\n"),
            KeyCode::Char('j') if control => self.state.insert_input("\n"),
            KeyCode::Enter => {
                let text = self.state.input.clone();
                self.send(&text).await?;
                self.state.clear_input();
            }
            KeyCode::Up => self.state.move_input_line(-1),
            KeyCode::Down => self.state.move_input_line(1),
            KeyCode::Left => self.state.move_input_left(),
            KeyCode::Right => self.state.move_input_right(),
            KeyCode::Home => self.state.move_input_to_line_start(),
            KeyCode::End => self.state.move_input_to_line_end(),
            KeyCode::Delete => self.state.delete_input(),
            KeyCode::Backspace => self.state.backspace_input(),
            // AltGr comes as Ctrl+Alt, together with the sign that it makes: "@" or "{" on many keyboards.
            KeyCode::Char(c) if control == alt && !(control && c.is_ascii_alphanumeric()) => {
                self.state.insert_input(c.encode_utf8(&mut [0; 4]))
            }
            _ => {}
        }
        Ok(())
    }

    /// Shows the session this many places further in the list.
    async fn select(&mut self, offset: isize) -> Result<()> {
        self.state.select(offset);
        self.exit_armed = None;
        self.sync_subscription().await
    }

    fn settings_key(&mut self, key: KeyCode) {
        let Some(overlay) = self.state.settings.as_mut() else { return };
        match key {
            KeyCode::Esc | KeyCode::F(6) => self.state.settings = None,
            KeyCode::Left | KeyCode::BackTab => {
                overlay.prev_section();
                self.state.box_scroll = 0;
            }
            KeyCode::Right | KeyCode::Tab => {
                overlay.next_section();
                self.state.box_scroll = 0;
            }
            KeyCode::Up => self.state.scroll_box(-1),
            KeyCode::Down => self.state.scroll_box(1),
            KeyCode::PageUp => self.state.scroll_box(-8),
            KeyCode::PageDown => self.state.scroll_box(8),
            _ => {}
        }
    }

    async fn open_chooser(&mut self, key: KeyCode) -> Result<()> {
        let mut ids = Vec::new();
        let (field, title, items): (_, _, Vec<String>) = match key {
            KeyCode::F(3) => {
                let list = self.rpc.call("model.list", json!({})).await?;
                let models = list["items"].as_array().into_iter().flatten();
                let names = models.map(|m| format!("{}/{}", string(m, "provider_id"), string(m, "model_id")));
                ("explicit_model", "Model", names.collect())
            }
            KeyCode::F(4) => ("thinking", "Thinking effort", THINKING_LEVELS.map(str::to_owned).into()),
            KeyCode::F(5) => ("baseline_tier", "Tier", TIERS.map(str::to_owned).into()),
            _ => {
                ids.clone_from(&self.state.order);
                let title = |id| self.state.sessions.get(id).map_or("", |session| &session.title).to_owned();
                (SESSION, "Sessions", ids.iter().map(title).collect())
            }
        };
        let current = self.state.current().map_or("", |session| match field {
            "thinking" => &session.thinking,
            "baseline_tier" => &session.tier,
            SESSION => &session.id,
            _ => &session.model,
        });
        // A session can name its model without the provider.
        let is_current = |item: &String| {
            item == current
                || (field == "explicit_model" && item.rsplit_once('/').is_some_and(|(_, model)| model == current))
        };
        let values = if ids.is_empty() { &items } else { &ids };
        let current = if current.is_empty() { None } else { values.iter().position(is_current) };
        let (selected, filter) = (current.unwrap_or(0), String::new());
        self.state.chooser = Some(Choice { title, field, items, ids, selected, current, filter });
        Ok(())
    }

    async fn chooser_key(&mut self, key: KeyEvent) -> Result<()> {
        let Some(choice) = self.state.chooser.as_mut() else { return Ok(()) };
        match (key.code, choice.field) {
            (KeyCode::Esc, _) => self.state.chooser = None,
            (KeyCode::Up, _) => choice.step(-1),
            (KeyCode::Down, _) => choice.step(1),
            // The key that opened the list goes round in it.
            (KeyCode::F(4), "thinking") | (KeyCode::F(5), "baseline_tier") => {
                let before = choice.selected;
                choice.step(1);
                if choice.selected == before {
                    choice.step(-(choice.items.len() as isize));
                }
            }
            (KeyCode::Backspace, _) => {
                let mut filter = choice.filter.clone();
                filter.pop();
                choice.set_filter(filter);
            }
            (KeyCode::Char(c), _) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                choice.set_filter(format!("{}{c}", choice.filter));
            }
            (KeyCode::Enter, field) => {
                let Some(value) = choice.value().cloned() else { return Ok(()) };
                self.state.chooser = None;
                if field == SESSION {
                    self.state.switch_selected(Some(value));
                    self.exit_armed = None;
                    self.sync_subscription().await?;
                } else {
                    self.change(field, &value).await?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}
