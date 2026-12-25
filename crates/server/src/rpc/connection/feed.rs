//! The events that a connection follows, and when to look for new ones.

use super::CloseReason;
use crate::replay::{Dispatcher, Subscription};
use serde_json::Value;
use std::time::Duration;
use tokio::{
    sync::watch,
    time::{Interval, MissedTickBehavior},
};

pub(super) struct Feed {
    dispatcher: Dispatcher,
    subscription: Option<Subscription>,
    changes: watch::Receiver<u64>,
    tick: Interval,
    /// Version of the event log at the last look: while it stays the same there is nothing to read.
    seen: Option<(u64, u64)>,
    /// The last page was part of a replay that goes on: the next one is due at once. Only while pages
    /// bring something, otherwise the loop would spin.
    draining: bool,
}

impl Feed {
    pub(super) fn new(dispatcher: Dispatcher) -> Self {
        let mut tick = tokio::time::interval(Duration::from_millis(200));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let changes = dispatcher.subscribe_changes();
        Self { dispatcher, subscription: None, changes, tick, seen: None, draining: false }
    }

    /// Follows a new subscription, whose first page is on its way to the client.
    pub(super) fn start(&mut self, subscription: Subscription, first_page: &[Value]) {
        self.draining = !first_page.is_empty() && subscription.replay_pending();
        self.seen = None;
        self.subscription = Some(subscription);
    }

    /// Waits until it is time for the next look.
    pub(super) async fn due(&mut self) {
        if self.draining {
            tokio::task::yield_now().await;
        } else if self.subscription.is_none() {
            self.tick.tick().await;
        } else {
            let ended = tokio::select! {
                _ = self.tick.tick() => false,
                change = self.changes.changed() => change.is_err(),
            };
            if ended {
                self.tick.tick().await;
            }
        }
    }

    /// The next page. `force` looks even if the log seems unchanged: another process may have written to it.
    pub(super) async fn page(&mut self, force: bool) -> Result<Vec<Value>, CloseReason> {
        self.draining = false;
        let Some(mut subscription) = self.subscription.take() else { return Ok(Vec::new()) };
        if !subscription.replay_pending() {
            // Sampled before the look: a change during it must cause another one.
            let version = self.dispatcher.replay_version();
            if !force && self.seen == Some(version) {
                self.subscription = Some(subscription);
                return Ok(Vec::new());
            }
            self.seen = Some(version);
        }
        let through = subscription.through;
        let dispatcher = self.dispatcher.clone();
        let (subscription, messages) = crate::blocking(move || {
            let messages = dispatcher.poll(&mut subscription)?;
            Ok((subscription, messages))
        })
        .await
        .map_err(|error| CloseReason::SubscriptionPollError { error, through })?;
        self.draining = !messages.is_empty() && subscription.replay_pending();
        self.subscription = Some(subscription);
        Ok(messages)
    }
}
