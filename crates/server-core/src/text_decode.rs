//! Plain-text projection helpers for stored message/block blobs.

use harness_types::events::Block;

pub fn decode_text(bytes: &[u8]) -> String {
    if let Ok(blocks) = serde_json::from_slice::<Vec<Block>>(bytes) {
        return plain_text(&blocks);
    }
    if let Ok(message) = serde_json::from_slice::<harness_types::Message>(bytes) {
        return plain_text(&message.blocks);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

pub fn plain_text(blocks: &[Block]) -> String {
    blocks
        .iter()
        .filter_map(|b| {
            if let Block::Text { text } = b {
                Some(text.as_str())
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}
