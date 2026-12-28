//! What the model gets of the result of a call.

use base64::Engine as _;
use harness_store::Store;
use harness_types::ToolImage;
use serde_json::Value;

#[derive(Clone, Debug)]
pub struct McpCallOutput {
    pub output: String,
    pub is_error: bool,
    pub images: Vec<ToolImage>,
}

pub(super) fn decode_mcp_call_result(server: &str, tool: &str, result: Value, store: Option<&Store>) -> McpCallOutput {
    let is_error = result.get("isError").and_then(Value::as_bool).unwrap_or(false);
    let structured = result.get("structuredContent").filter(|v| !v.is_null()).cloned();
    let structured_dims = structured.as_ref().and_then(|s| {
        let w = s.get("width").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok())?;
        let h = s.get("height").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok())?;
        Some((w, h))
    });

    let mut text_parts = Vec::new();
    let mut images = Vec::new();

    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for (idx, item) in items.iter().enumerate() {
            match item.get("type").and_then(Value::as_str).unwrap_or("text") {
                "text" => {
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        if !t.is_empty() {
                            text_parts.push(t.to_owned());
                        }
                    }
                }
                "image" => {
                    let declared = item.get("mimeType").and_then(Value::as_str).unwrap_or("image/png");
                    let b64 = item.get("data").and_then(Value::as_str).unwrap_or("");
                    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
                        // What the server says counts only for formats that cannot be read here.
                        let (mime, width, height) = crate::images::sniff_image(&bytes).unwrap_or_else(|| {
                            let (width, height) = structured_dims.unwrap_or_default();
                            (declared, width, height)
                        });
                        if let Some(st) = store {
                            if let Ok(blob) = st.put_blob(&bytes, mime) {
                                let ext = match mime {
                                    "image/jpeg" | "image/jpg" => "jpg",
                                    "image/webp" => "webp",
                                    "image/gif" => "gif",
                                    _ => "png",
                                };
                                images.push(ToolImage {
                                    blob,
                                    path: format!("mcp://{server}/{tool}/{idx}.{ext}"),
                                    width,
                                    height,
                                    drawn: None,
                                });
                            }
                        }
                    } else {
                        text_parts.push(format!("[invalid base64 image: {declared}]"));
                    }
                }
                "audio" => {
                    let mime = item.get("mimeType").and_then(Value::as_str).unwrap_or("audio/wav");
                    let approx_bytes = item.get("data").and_then(Value::as_str).map(|s| s.len() * 3 / 4).unwrap_or(0);
                    text_parts.push(format!("[audio omitted: {mime}, ~{approx_bytes} bytes]"));
                }
                _ => {
                    if let Ok(s) = serde_json::to_string(item) {
                        text_parts.push(s);
                    }
                }
            }
        }
    }

    // The specification asks servers to send the same value in a text block as well.
    let sent =
        |value: &Value| text_parts.iter().any(|text| serde_json::from_str::<Value>(text).is_ok_and(|v| v == *value));
    if let Some(value) = structured.filter(|value| !sent(value)) {
        text_parts.push(if text_parts.is_empty() { value.to_string() } else { format!("[structuredContent] {value}") });
    }

    if text_parts.is_empty() && !images.is_empty() {
        text_parts.push(format!("received {} image(s) from {server}/{tool}", images.len()));
    }

    let output = if text_parts.is_empty() {
        serde_json::to_string(&result).unwrap_or_else(|_| "{}".to_owned())
    } else {
        text_parts.join("\n")
    };

    McpCallOutput { output: crate::output_limit::clip(&output, crate::output_limit::MODEL_CHARS), is_error, images }
}
