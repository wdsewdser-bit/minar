//! Sessions with a fake model: what the devices see, and what the model gets to read.

mod anti_slump;
mod commands;
pub mod devices;
mod features;
mod notes;
mod resume;
mod rewind;
mod tiers;
mod tools;

use harness_types::{Block, PreparedRequest};
use serde_json::Value;

use crate::support::{Chat, TestServer};

/// A session with everything off but this.
async fn chat_with(server: &TestServer, name: &str, features: Value) -> Chat {
    let mut chat = server.chat(name, "vanilla_classic").await;
    chat.set_features(features).await;
    chat
}

/// The last request of the turn that this prompt starts.
async fn request_of(server: &TestServer, chat: &mut Chat, prompt: &str) -> PreparedRequest {
    server.model.take_requests();
    chat.turn(prompt).await;
    server.model.take_requests().pop().expect("a request")
}

/// All that the tools returned so far, as the model reads it.
fn tool_outputs(request: &PreparedRequest) -> String {
    let output = |block: &Block| match block {
        Block::ToolResult { content, .. } => Some(content.clone()),
        _ => None,
    };
    let outputs: Vec<_> = request.messages.iter().flat_map(|message| &message.blocks).filter_map(output).collect();
    outputs.join("\n")
}

/// Whether the model reads this at the end of the conversation, where it does not change the cached part.
fn ends_with_note(request: &PreparedRequest, text: &str) -> bool {
    request.messages.iter().rev().take(2).flat_map(|message| &message.blocks).any(|block| match block {
        Block::PrefetchedContext { slices } => slices.iter().any(|slice| slice.verbatim_lines.contains(text)),
        Block::HarnessNote { source, text: note } => source == "harness_runtime" && note.contains(text),
        _ => false,
    })
}
