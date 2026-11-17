//! Transport-only image encoding. Historical messages contain BlobRef, never base64 text.
use crate::{resolve_image_base64, ImageResolver, ProviderError};
use harness_types::ToolImage;
use serde_json::{json, Value};
pub(crate) fn anthropic(
    text: &str,
    images: &[ToolImage],
    resolver: Option<&dyn ImageResolver>,
) -> Result<Value, ProviderError> {
    if images.is_empty() {
        return Ok(json!(text));
    }
    let mut content = vec![json!({"type":"text","text":text})];
    for image in images {
        let data = resolve_image_base64(resolver, &image.blob)?;
        content.push(json!({"type":"image","source":{"type":"base64","media_type":image.blob.media_type,"data":data}}));
    }
    Ok(json!(content))
}
pub(crate) fn responses(
    text: &str,
    images: &[ToolImage],
    resolver: Option<&dyn ImageResolver>,
) -> Result<Value, ProviderError> {
    if images.is_empty() {
        return Ok(json!(text));
    }
    let mut content = vec![json!({"type":"input_text","text":text})];
    for image in images {
        let data = resolve_image_base64(resolver, &image.blob)?;
        content.push(json!({"type":"input_image","image_url":format!("data:{};base64,{data}",image.blob.media_type)}));
    }
    Ok(json!(content))
}
pub(crate) fn fallback(text: &str, images: &[ToolImage]) -> String {
    let mut out = text.to_owned();
    for image in images {
        out.push_str(&format!(
            "
{}",
            image.placeholder()
        ));
    }
    out
}
