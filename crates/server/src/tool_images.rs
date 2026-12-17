//! Typed image results: validate/retain references, publish previews, encode bytes only at transport.
use crate::runtime_bridge::{ProviderEntry, SessionToolRunner};
use harness_providers::ImageResolver;
use harness_runtime::actor::ToolExecResult;
use harness_store::Store;
use harness_types::{Block, PreparedRequest, ProviderError, ToolImage};
use serde_json::{json, Value};
fn id(session: &str, image: &ToolImage) -> String {
    format!(
        "att_tool_{}",
        blake3::hash(format!("{session}:{}", image.blob.blake3).as_bytes()).to_hex()
    )
}
pub fn visible_with_table(
    table: &harness_providers::CapabilityTable,
    entry: &ProviderEntry,
    model: &str,
    agy_gateway: bool,
) -> bool {
    // AGY native batches carry no images; only the Gemini gateway route does.
    if entry.kind == "agy" && !agy_gateway {
        return false;
    }
    table
        .resolve(&entry.id, &entry.kind, model)
        .map(|m| m.supports_vision())
        .unwrap_or_else(|| {
            entry
                .provider
                .as_ref()
                .map(|p| p.capabilities().supports_vision)
                .unwrap_or(entry.kind == "claude" || entry.kind == "claude-bridge")
        })
}
#[allow(dead_code)]
pub fn visible(entry: &ProviderEntry, model: &str) -> bool {
    let table = harness_providers::capabilities::CapabilityTable::default();
    visible_with_table(&table, entry, model, false)
}
pub fn downgrade(request: &mut PreparedRequest) {
    for message in &mut request.messages {
        for block in &mut message.blocks {
            if let Block::ToolResult {
                images, content, ..
            } = block
            {
                for image in images.drain(..) {
                    content.push_str(&format!(
                        "
{}",
                        image.placeholder()
                    ));
                }
            }
        }
    }
}
pub(super) fn retain(
    runner: &SessionToolRunner,
    call: &harness_types::CallId,
    name: &str,
    result: &mut ToolExecResult,
) {
    if result.images.is_empty() {
        return;
    }
    let resolver = crate::image_resolver::StoreImageResolver(runner.store.clone());
    let checked = (|| -> Result<(), String> {
        if result.images.len() > 8
            || result.images.iter().map(|i| i.blob.bytes).sum::<u64>() > 20 * 1024 * 1024
        {
            return Err("tool image limit exceeded (8 images / 20 MiB)".into());
        }
        for image in &result.images {
            if !matches!(
                image.blob.media_type.as_str(),
                "image/png" | "image/jpeg" | "image/webp" | "image/gif"
            ) || image.width == 0
                || image.height == 0
            {
                return Err("invalid typed tool image".into());
            }
            resolver.resolve(&image.blob).map_err(|e| e.to_string())?;
        }
        let sid = runner.session_id.clone();
        let refs = result.images.clone();
        runner.store.write_with(move|tx,_|{for image in refs{tx.execute("INSERT OR IGNORE INTO attachment(id,session_id,blob_hash,name,media_type,bytes,created_at_ms,claimed) VALUES(?1,?2,?3,?4,?5,?6,?7,1)",(&id(&sid,&image),&sid,&image.blob.blake3,"screenshot",&image.blob.media_type,image.blob.bytes as i64,crate::auth::now_ms()))?;}Ok(())}).map_err(|e|e.to_string())?;
        Ok(())
    })();
    if let Err(error) = checked {
        result.images.clear();
        result.is_error = true;
        result.output.push_str(&format!(
            "
TOOL_IMAGE_REJECTED: {error}"
        ));
        return;
    }
    let images:Vec<Value>=result.images.iter().map(|image|json!({"blob":image.blob,"path":image.path,"width":image.width,"height":image.height,"url":format!("/api/sessions/{}/attachments/{}",runner.session_id,id(&runner.session_id,image))})).collect();
    crate::runtime_bridge::append_observed_event(
        &runner.dispatcher,
        runner.tool_event_session_id(),
        "tool.state",
        None,
        json!({"call_id":call.as_str(),"name":name,"state":if result.is_error{"failed"}else{"completed"},"images":images}),
        None,
        crate::auth::now_ms(),
    );
}
/// report 附图：登记为本会话已认领附件并返回预览载荷（与工具图片同形）。
/// Report images: register as claimed attachments of the event session and return previews shaped like tool images.
pub(crate) fn publish_report_images(
    store: &Store,
    session: &str,
    images: &[harness_types::ToolImage],
) -> Result<Vec<Value>, String> {
    if images.is_empty() {
        return Ok(Vec::new());
    }
    let sid = session.to_owned();
    let refs = images.to_vec();
    store
        .write_with(move |tx, _| {
            for image in refs {
                let name = std::path::Path::new(&image.path)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "report-image".to_owned());
                tx.execute("INSERT OR IGNORE INTO attachment(id,session_id,blob_hash,name,media_type,bytes,created_at_ms,claimed) VALUES(?1,?2,?3,?4,?5,?6,?7,1)",(&id(&sid,&image),&sid,&image.blob.blake3,&name,&image.blob.media_type,image.blob.bytes as i64,crate::auth::now_ms()))?;
            }
            Ok(())
        })
        .map_err(|e| format!("REPORT_IMAGE_STORE_FAILED: {e}"))?;
    Ok(images
        .iter()
        .map(|image| json!({"blob":image.blob,"path":image.path,"width":image.width,"height":image.height,"url":format!("/api/sessions/{session}/attachments/{}",id(session,image))}))
        .collect())
}
pub fn mcp_content(
    store: Option<&Store>,
    result: &ToolExecResult,
    vision: bool,
) -> Result<Vec<Value>, ProviderError> {
    let mut text = result.output.clone();
    if !vision {
        for image in &result.images {
            text.push_str(&format!(
                "
{}",
                image.placeholder()
            ));
        }
    }
    let mut content = vec![json!({"type":"text","text":text})];
    if vision {
        for image in &result.images {
            let store = store.ok_or_else(|| ProviderError::Protocol {
                message: "tool image store unavailable".into(),
            })?;
            let data = harness_providers::encode_base64(
                &crate::image_resolver::StoreImageResolver(store.clone()).resolve(&image.blob)?,
            );
            content.push(json!({"type":"image","mimeType":image.blob.media_type,"data":data}));
        }
    }
    Ok(content)
}

#[cfg(test)]
mod gateway_tests {
    use super::*;
    #[test]
    fn agy_images_follow_the_gateway_switch() {
        let table = harness_providers::capabilities::CapabilityTable::default();
        let entry = ProviderEntry {
            id: "agy".into(), kind: "agy".into(), base_url: String::new(),
            models: vec![], has_key: true, provider: None,
        };
        assert!(!visible_with_table(&table, &entry, "gemini-3-pro", false));
        // Gateway on: resolution falls through to the normal model lookup.
        let expected = table.resolve("agy", "agy", "gemini-3-pro").map(|m| m.supports_vision()).unwrap_or(false);
        assert_eq!(visible_with_table(&table, &entry, "gemini-3-pro", true), expected);
    }
}
