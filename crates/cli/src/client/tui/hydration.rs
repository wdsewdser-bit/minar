//! Reads long messages in the background: their events carry only the start.

use super::model::message_id;
use crate::client::{messages::read_message, rpc::RpcClient, string, Result};
use serde_json::Value;
use std::sync::Arc;
use tokio::{sync::Semaphore, task::JoinSet};

/// How many messages are read at the same time.
const CONCURRENCY: usize = 8;

/// A message that was read. A field is None when its event had all of it.
pub(super) struct Hydrated {
    pub(super) session_id: String,
    pub(super) message_id: String,
    pub(super) role: String,
    pub(super) text: Option<Result<String>>,
    pub(super) reasoning: Option<Result<String>>,
}

/// The messages that are being read. Dropping it stops them.
pub(super) struct Hydrations {
    tasks: JoinSet<Hydrated>,
    permits: Arc<Semaphore>,
}

impl Default for Hydrations {
    fn default() -> Self {
        Self { tasks: JoinSet::new(), permits: Arc::new(Semaphore::new(CONCURRENCY)) }
    }
}

impl Hydrations {
    /// Starts to read what this event left out.
    pub(super) fn start(&mut self, client: RpcClient, event: &Value) {
        let data = &event["data"];
        let text_deferred = data["content_deferred"] == true;
        let reasoning_deferred = data["reasoning_deferred"] == true;
        let session_id = string(event, "stream_id");
        let message_id = message_id(data);
        if !(text_deferred || reasoning_deferred)
            || matches!(session_id.as_str(), "" | "global")
            || message_id.is_empty()
        {
            return;
        }
        let sent_by = if event["type"] == "input.enqueued" { "user" } else { "assistant" };
        let role = data["role"].as_str().unwrap_or(sent_by).to_owned();
        let permits = self.permits.clone();
        self.tasks.spawn(async move {
            let _permit = permits.acquire_owned().await;
            let mut hydrated = Hydrated { session_id, message_id, role, text: None, reasoning: None };
            if text_deferred {
                hydrated.text = Some(hydrated.read(&client, None).await);
            }
            if reasoning_deferred {
                hydrated.reasoning = Some(hydrated.read(&client, Some("reasoning")).await);
            }
            hydrated
        });
    }

    /// The next message that was read. Waits for ever while none is being read.
    pub(super) async fn next(&mut self) -> Hydrated {
        while let Some(ended) = self.tasks.join_next().await {
            if let Ok(hydrated) = ended {
                return hydrated;
            }
        }
        std::future::pending().await
    }
}

impl Hydrated {
    async fn read(&self, client: &RpcClient, field: Option<&str>) -> Result<String> {
        read_message(client, &self.session_id, &self.message_id, field).await
    }
}
