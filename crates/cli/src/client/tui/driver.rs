//! The client without its terminal: the connection, what is on the screen and the calls that change it.

use super::{
    hydration::{Hydrated, Hydrations},
    model::State,
    pending_stop::PendingStop,
};
use crate::client::{approval::reply, live_blocks::LiveBlocks, rpc::Rpc, string, Error, Result};
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

/// A second Ctrl+C this soon after the first one ends the client.
const EXIT_CONFIRM_WINDOW: Duration = Duration::from_secs(2);
const NOTICE_TIME: Duration = Duration::from_secs(10);
const DIRECTORY_LIMIT: u64 = 100;
const DIRECTORY_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

pub struct Driver {
    pub state: State,
    pub(super) rpc: Rpc,
    pub(super) cwd: PathBuf,
    pub(super) live_blocks: LiveBlocks,
    pub(super) hydrations: Hydrations,
    pub(super) subscribed_session: Option<String>,
    pub(super) subscription_key: Option<String>,
    /// The list of the sessions changed since it was read.
    pub(super) directory_dirty: bool,
    pub(super) last_directory_refresh: Instant,
    /// The first Ctrl+C: the session on the screen and the time.
    pub(super) exit_armed: Option<(Option<String>, Instant)>,
    pub(super) exiting_by_interrupt: bool,
    /// The notice on the screen and since when it is there.
    shown_notice: (String, Instant),
    pending_stop: PendingStop,
}

impl Driver {
    pub async fn connect(url: &str, token: &str, cwd: PathBuf) -> std::result::Result<Self, Error> {
        Self::new(Rpc::connect(url, token).await?, None, Some(cwd)).await
    }

    pub(super) async fn new(rpc: Rpc, selected: Option<String>, cwd: Option<PathBuf>) -> Result<Self> {
        let mut driver = Self {
            state: State { selected, connected: true, ..Default::default() },
            rpc,
            cwd: cwd.map_or_else(std::env::current_dir, Ok)?,
            live_blocks: LiveBlocks::default(),
            hydrations: Hydrations::default(),
            subscribed_session: None,
            subscription_key: None,
            directory_dirty: false,
            last_directory_refresh: Instant::now(),
            exit_armed: None,
            exiting_by_interrupt: false,
            shown_notice: (String::new(), Instant::now()),
            pending_stop: PendingStop::default(),
        };
        driver.refresh_directory().await?;
        driver.subscribe().await?;
        Ok(driver)
    }

    async fn refresh_directory(&mut self) -> Result<()> {
        let list = self.rpc.call("session.list", json!({"limit": DIRECTORY_LIMIT})).await?;
        self.state.directory(&list);
        self.directory_dirty = false;
        self.last_directory_refresh = Instant::now();
        Ok(())
    }

    /// Subscribes to the session on the screen when that is another one now.
    pub(super) async fn sync_subscription(&mut self) -> Result<()> {
        if self.state.selected == self.subscribed_session {
            return Ok(());
        }
        self.subscribe().await
    }

    /// Subscribes to the session on the screen only, and to the global stream for the list of the
    /// sessions. The server ends the subscription that this connection had before.
    async fn subscribe(&mut self) -> Result<()> {
        let target = self.state.selected.clone();
        let sessions: Vec<_> = target.iter().collect();
        let params = json!({"session_ids": sessions, "include_global": true, "mode": "baseline"});
        let accepted = self.rpc.call("event.subscribe", params).await?;
        self.subscription_key = accepted["subscription_key"].as_str().filter(|key| !key.is_empty()).map(str::to_owned);
        self.live_blocks = LiveBlocks::default();
        self.subscribed_session = target;
        self.state.synced = false;
        Ok(())
    }

    /// What is due from time to time.
    pub async fn tick(&mut self) -> Result<()> {
        if !self.state.synced {
            return Ok(());
        }
        if self.directory_dirty || self.last_directory_refresh.elapsed() >= DIRECTORY_REFRESH_INTERVAL {
            self.refresh_directory().await?;
        }
        self.sync_subscription().await
    }

    /// Takes a notice off the screen when there was time to read it.
    pub(super) fn expire_notice(&mut self, now: Instant) {
        if self.shown_notice.0 != self.state.notice {
            self.shown_notice = (self.state.notice.clone(), now);
        } else if self.state.connected && now.duration_since(self.shown_notice.1) >= NOTICE_TIME {
            self.state.notice.clear();
        }
    }

    pub async fn new_session(&mut self) -> Result<String> {
        let path = std::fs::canonicalize(&self.cwd)?;
        let result = self.rpc.mutate("session.create", json!({"workspace_path": path, "title": "TUI"})).await?;
        let id = string(&result, "session_id");
        self.state.switch_selected(Some(id.clone()));
        self.exit_armed = None;
        self.refresh_directory().await?;
        self.sync_subscription().await?;
        Ok(id)
    }

    pub async fn send(&mut self, text: &str) -> Result<()> {
        if text.trim().is_empty() {
            return Ok(());
        }
        let had_session = self.state.selected.is_some();
        let sent = self.send_to_selected(text).await;
        if sent.is_err() && !had_session {
            // The session that was started for this text began with an empty draft.
            self.state.input = text.to_owned();
            self.state.input_cursor = text.len();
        }
        sent
    }

    async fn send_to_selected(&mut self, text: &str) -> Result<()> {
        let session = match self.state.selected.clone() {
            Some(session) => session,
            None => self.new_session().await?,
        };
        let summary = self.rpc.call("session.get", json!({"session_id": session})).await?;
        let params = json!({
            "session_id": session,
            "expected_seq": summary["view_revision"],
            "delivery": "queue",
            "content": [{"type": "text", "text": text}],
        });
        let result = self.rpc.mutate("turn.send", params).await?;
        self.pending_stop.sent(&session, &string(&result, "input_id"));
        self.exit_armed = None;
        self.state.scroll = 0;
        if self.state.current().is_some_and(|session| session.run.is_some()) {
            self.state.notice = "Queued: it is sent when this turn is over".into();
        }
        Ok(())
    }

    /// Changes a setting of the session on the screen.
    pub async fn change(&mut self, field: &str, value: &str) -> Result<()> {
        let id = self
            .state
            .selected
            .clone()
            .ok_or_else(|| Error::client("No session is open: press Ctrl+N for a new one"))?;
        let summary = self.rpc.call("session.get", json!({"session_id": id})).await?;
        let mut patch = json!({});
        patch[field] = json!(value);
        let params = json!({"session_id": id, "expected_seq": summary["view_revision"], "patch": patch});
        self.rpc.mutate("session.update", params).await?;
        let name = match field {
            "thinking" => "Thinking effort",
            "baseline_tier" => "Tier",
            _ => "Model",
        };
        self.state.notice = format!("{name} is now {value}");
        self.directory_dirty = true;
        Ok(())
    }

    pub async fn approve(&mut self, choice: &str) -> Result<()> {
        let approval = self
            .state
            .current()
            .and_then(|session| session.approvals.values().next())
            .cloned()
            .ok_or_else(|| Error::client("No permission is waiting"))?;
        reply(&mut self.rpc, &approval, choice).await?;
        // Only the authoritative permission.resolved event removes the card on every client.
        self.state.notice.clear();
        Ok(())
    }

    /// Ctrl+C: stops the turn on the screen. Returns whether it asks to end the client.
    pub(super) async fn interrupt(&mut self) -> Result<bool> {
        self.interrupt_at(Instant::now()).await
    }

    pub(super) async fn interrupt_at(&mut self, now: Instant) -> Result<bool> {
        if let Some((session, at)) = &self.exit_armed {
            if *session == self.state.selected && now.duration_since(*at) <= EXIT_CONFIRM_WINDOW {
                self.exiting_by_interrupt = true;
                return Ok(true);
            }
        }
        self.exit_armed = Some((self.state.selected.clone(), now));
        let running = self.state.current().and_then(|session| Some((session.id.clone(), session.run.clone()?)));
        if let Some((session, run)) = running {
            self.pending_stop.forget(&session); // Interrupt the current run, not later queued prompts.
            self.interrupt_run(session, run).await?;
            self.state.notice = "Stopping; Ctrl+C again exits".into();
        } else if self.pending_stop.arm(self.state.selected.as_deref()) {
            self.state.notice = "Ctrl+C again exits; queued input will stop when it starts".into();
        } else {
            self.state.notice = "Nothing is running here; Ctrl+C again exits".into();
        }
        Ok(false)
    }

    async fn interrupt_run(&self, session: String, run: String) -> Result<Value> {
        self.rpc.mutate("turn.interrupt", json!({"session_id": session, "run_id": run})).await
    }

    /// Waits for the next message of the server and takes it in. Connects again when the connection is lost.
    pub async fn receive(&mut self) -> Result<()> {
        tokio::select! {
            biased;
            hydrated = self.hydrations.next() => {
                self.show_hydrated(hydrated);
                Ok(())
            }
            incoming = self.rpc.events.recv() => match incoming {
                Some(notification) => self.apply(notification).await,
                None => self.reconnect().await,
            },
        }
    }

    pub(super) fn show_hydrated(&mut self, hydrated: Hydrated) {
        let Hydrated { session_id, message_id, role, text, reasoning } = hydrated;
        match text {
            Some(Ok(text)) => self.state.show_whole_text(&session_id, &message_id, &role, &text),
            Some(Err(error)) => {
                self.state.notice = format!("Showing a preview; the full message could not be read: {error}");
            }
            None => {}
        }
        match reasoning {
            Some(Ok(reasoning)) => self.state.show_whole_reasoning(&session_id, &message_id, &reasoning),
            Some(Err(error)) => {
                self.state.notice = format!("Showing a preview; the full thinking could not be read: {error}");
            }
            None => {}
        }
    }

    /// Takes in one message of the server.
    pub(super) async fn apply(&mut self, notification: Value) -> Result<()> {
        let params = &notification["params"];
        match notification["method"].as_str().unwrap_or("") {
            "subscription.snapshot" => {
                for event in params["timeline"].as_array().into_iter().flatten() {
                    if self.state.event(event) {
                        self.hydrations.start(self.rpc.client(), event);
                    }
                }
                for block in params["live_blocks"].as_array().into_iter().flatten() {
                    self.live_blocks.snapshot(block);
                    self.state.live(block);
                }
            }
            "subscription.synced" => {
                // The end of a subscription that another one has replaced says nothing about this one.
                let key = params["subscription_key"].as_str().filter(|key| !key.is_empty());
                if key.is_none() || self.subscription_key.is_none() || self.subscription_key.as_deref() == key {
                    self.state.synced = true;
                }
            }
            "event" => self.event(params).await?,
            "stream.snapshot" => {
                self.live_blocks.snapshot(params);
                self.state.live(params);
            }
            "stream.delta" => {
                if let Some(delta) = self.live_blocks.delta_applied(params) {
                    self.state.live_delta(&delta);
                }
            }
            "server.warning" => self.state.notice = "The server reports a problem: see its log".into(),
            _ => {}
        }
        Ok(())
    }

    async fn event(&mut self, event: &Value) -> Result<()> {
        if !self.state.event(event) {
            return Ok(());
        }
        self.hydrations.start(self.rpc.client(), event);
        match event["type"].as_str().unwrap_or("") {
            "message.finalized" => self.live_blocks.retire(&string(&event["data"], "message_id")),
            "session.listed" | "session.deleted" | "session.created" | "session.changed" => self.directory_dirty = true,
            _ => {}
        }
        self.sync_subscription().await?;
        if let Some((session, run)) = self.pending_stop.on_event(event) {
            self.interrupt_run(session, run).await?;
        }
        Ok(())
    }
}
