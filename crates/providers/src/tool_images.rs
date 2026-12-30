//! How each channel shows the pictures of a tool result. The history holds references to them, never their bytes.

use harness_types::{format_harness_note, BlobRef, ToolImage};
use serde_json::{json, Value};

use crate::{resolve_image_base64, ImageResolver, ProviderError};

/// Marks the user message that shows the pictures of tool results to a Chat Completions model.
const CHAT_NOTE_SOURCE: &str = "tool_images";

pub(crate) fn anthropic(
    text: &str,
    images: &[ToolImage],
    vision: bool,
    resolver: Option<&dyn ImageResolver>,
) -> Result<Value, ProviderError> {
    if images.is_empty() || !vision {
        return Ok(json!(fallback(text, images)));
    }
    let mut content = vec![json!({ "type": "text", "text": beside(text, images) })];
    for image in images {
        let data = resolve_image_base64(resolver, &image.blob)?;
        let source = json!({ "type": "base64", "media_type": image.blob.media_type, "data": data });
        content.push(json!({ "type": "image", "source": source }));
    }
    content.extend(below(images).map(|text| json!({ "type": "text", "text": text })));
    Ok(json!(content))
}

pub(crate) fn responses(
    text: &str,
    images: &[ToolImage],
    vision: bool,
    resolver: Option<&dyn ImageResolver>,
) -> Result<Value, ProviderError> {
    if images.is_empty() || !vision {
        return Ok(json!(fallback(text, images)));
    }
    let mut content = vec![json!({ "type": "input_text", "text": beside(text, images) })];
    for image in images {
        content.push(responses_image(resolver, &image.blob)?);
    }
    content.extend(below(images).map(|text| json!({ "type": "input_text", "text": text })));
    Ok(json!(content))
}

pub(crate) fn responses_image(resolver: Option<&dyn ImageResolver>, blob: &BlobRef) -> Result<Value, ProviderError> {
    Ok(json!({ "type": "input_image", "image_url": data_uri(resolver, blob)? }))
}

/// The text of a tool result for a model that does not get its pictures.
pub(crate) fn fallback(text: &str, images: &[ToolImage]) -> String {
    with_lines(text, not_drawn(images).map(ToolImage::placeholder))
}

/// The text of a tool result for a model that sees its pictures.
pub(crate) fn beside<'a>(text: &'a str, images: &'a [ToolImage]) -> &'a str {
    images.iter().find_map(|image| image.drawn.as_deref()).map_or(text, |drawn| &drawn.above)
}

/// What such a model reads behind the pictures.
pub(crate) fn below<'a>(images: impl IntoIterator<Item = &'a ToolImage>) -> Option<&'static str> {
    images.into_iter().find_map(|image| image.drawn.as_deref()?.below)
}

/// The pictures that are not only the text of the result once more.
fn not_drawn(images: &[ToolImage]) -> impl Iterator<Item = &ToolImage> {
    images.iter().filter(|image| image.drawn.is_none())
}

/// The text of a tool result on Chat Completions, where a tool message is text only.
pub(crate) fn chat_result(text: &str, images: &[ToolImage]) -> String {
    let line = |image: &ToolImage| format!("{}；图片附在这批工具结果之后，没有附上则模型不可见", image.caption());
    with_lines(beside(text, images), not_drawn(images).map(line))
}

/// Shows the pictures of a batch of tool results. Belongs right behind the last of them.
pub(crate) fn chat_message(
    images: &[&ToolImage],
    resolver: Option<&dyn ImageResolver>,
) -> Result<Value, ProviderError> {
    let names: Vec<&str> = images.iter().map(|image| image.path.as_str()).collect();
    let note = format_harness_note(CHAT_NOTE_SOURCE, &format!("以上工具结果的图片，依次为：{}", names.join("、")));
    let mut content = vec![json!({ "type": "text", "text": note })];
    for image in images {
        content.push(chat_image(resolver, &image.blob)?);
    }
    content.extend(below(images.iter().copied()).map(|text| json!({ "type": "text", "text": text })));
    Ok(json!({ "role": "user", "content": content }))
}

pub(crate) fn chat_image(resolver: Option<&dyn ImageResolver>, blob: &BlobRef) -> Result<Value, ProviderError> {
    Ok(json!({ "type": "image_url", "image_url": { "url": data_uri(resolver, blob)? } }))
}

/// Servers word this in too many ways to list them, so every rejected request counts. Some answer with a server error
/// or an error event, but then name the pictures.
pub(crate) fn may_refuse_images(error: &ProviderError) -> bool {
    let text = error.to_string().to_ascii_lowercase();
    matches!(error, ProviderError::Protocol { message } if message.starts_with("HTTP 4"))
        || ["image", "multimodal", "multi-modal", "vision"].iter().any(|word| text.contains(word))
}

fn data_uri(resolver: Option<&dyn ImageResolver>, blob: &BlobRef) -> Result<String, ProviderError> {
    Ok(format!("data:{};base64,{}", blob.media_type, resolve_image_base64(resolver, blob)?))
}

fn with_lines(text: &str, lines: impl Iterator<Item = String>) -> String {
    lines.fold(text.to_owned(), |text, line| format!("{text}\n{line}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_rejected_request_and_every_error_about_pictures_can_be_a_refusal() {
        let protocol = |message: &str| ProviderError::Protocol { message: message.into() };
        for error in [
            protocol("HTTP 400 client error: Failed to deserialize the JSON body: unknown variant `image_url`"),
            protocol("HTTP 400 client error: Unexpected role 'user' after role 'tool'"),
            protocol("HTTP 422 client error: Input should be a valid string"),
            protocol("some-model is not a multimodal model"),
            ProviderError::Transport {
                message: "HTTP 500 upstream error: image input is not supported".into(),
                retryable: true,
            },
        ] {
            assert!(may_refuse_images(&error), "{error}");
        }
        for error in [
            ProviderError::AuthRequired { message: "HTTP 401: invalid key".into() },
            ProviderError::RateLimited { message: "HTTP 429 rate limited: slow down".into(), retry_after_ms: None },
            ProviderError::Transport { message: "HTTP 503 upstream error: busy".into(), retryable: true },
            protocol("stream ended before the answer was complete"),
        ] {
            assert!(!may_refuse_images(&error), "{error}");
        }
    }
}
