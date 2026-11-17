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
    for m in &messages[first..=last] {
        for b in &m.blocks {
            let refs:Vec<&BlobRef>=match b{Block::Image{blob,..}=>vec![blob],Block::ToolResult{images,..} if restore_history=>images.iter().map(|i|&i.blob).collect(),_=>vec![]};
            for blob in refs {
                let store = store.ok_or_else(|| ProviderError::Protocol {
                    message: "image store unavailable".into(),
                })?;
                let data = harness_providers::encode_base64(
                    &StoreImageResolver(store.clone()).resolve(blob)?,
                );
                out.push(json!({"type":"image","source":{"type":"base64","media_type":blob.media_type,"data":data}}));
            }
        }
    }
    Ok(out)
}
