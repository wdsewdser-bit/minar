//! Store-backed native API and subscription image resolution.
use harness_providers::ImageResolver;
use harness_store::Store;
use harness_types::events::{BlobRef, Block, Message, Role};
use harness_types::ProviderError;
use serde_json::{json, Value};
pub struct StoreImageResolver(pub Store);
impl ImageResolver for StoreImageResolver {
    fn resolve(&self, blob: &BlobRef) -> Result<Vec<u8>, ProviderError> {
        let bytes = self
            .0
            .get_blob(&blob.blake3)
            .map_err(|e| ProviderError::Protocol {
                message: e.to_string(),
            })?
            .ok_or_else(|| ProviderError::Protocol {
                message: format!("Missing image blob {}", blob.blake3),
            })?;
        if BlobRef::from_bytes(&bytes, &blob.media_type).blake3 != blob.blake3
            || bytes.len() as u64 != blob.bytes
        {
            return Err(ProviderError::Protocol {
                message: "Image blob integrity mismatch".into(),
            });
        }
        Ok(bytes)
    }
}
pub fn native_images(
    store: Option<&Store>,
    messages: &[Message],
    restore_history: bool,
) -> Result<Vec<Value>, ProviderError> {
    let Some(last) = messages.iter().rposition(|m| m.role == Role::User) else {
        return Ok(vec![]);
    };
    let mut first = last;
    while first > 0 && messages[first - 1].role == Role::User {
        first -= 1;
    }
    let mut out = Vec::new();
    if restore_history {
        first = 0;
    }
    let current = messages[..=last]
        .iter()
        .rposition(|m| m.role != Role::User)
        .map_or(0, |i| i + 1);
    for (index, m) in messages.iter().enumerate().take(last + 1).skip(first) {
        for b in &m.blocks {
            // 恢复的历史图片会落在新的用户消息里，必须写明来源，否则模型当成用户本次发送
            // Restored images travel inside the new user message, so each one states its origin.
            let refs: Vec<(&BlobRef, Option<String>)> = match b {
                Block::Image { blob, .. } => vec![(blob, (index < current).then(|| {
                    "[历史消息里的图片，不是本次发送 / Image from an earlier message, not part of this one]".to_owned()
                }))],
                Block::ToolResult { images, .. } if restore_history => images.iter().map(|i| (&i.blob, Some(format!(
                    "[历史工具结果里的图片，由助手的工具产生，不是用户发送的 / Image produced by the assistant's tools earlier, not sent by the user: {}]",
                    i.path
                )))).collect(),
                _ => vec![],
            };
            for (blob, origin) in refs {
                let store = store.ok_or_else(|| ProviderError::Protocol {
                    message: "image store unavailable".into(),
                })?;
                let data = harness_providers::encode_base64(
                    &StoreImageResolver(store.clone()).resolve(blob)?,
                );
                if let Some(text) = origin {
                    out.push(json!({"type":"text","text":text}));
                }
                out.push(json!({"type":"image","source":{"type":"base64","media_type":blob.media_type,"data":data}}));
            }
        }
    }
    Ok(out)
}
