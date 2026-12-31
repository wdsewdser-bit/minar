//! Image generation on the ChatGPT subscription, used by h.image_gen.

use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use harness_types::ProviderError;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::beside_chat::{malformed, Side};
use super::ChatGptSession;
use crate::chatgpt::native;
use crate::RequestBody;

const MODEL: &str = "gpt-image-2";
/// One image takes about a minute, and nothing arrives before it is finished.
const TIMEOUT: Duration = Duration::from_secs(300);
const MAX_RESPONSE_BYTES: usize = 96 * 1024 * 1024;
/// Same cap as the Codex client.
pub const MAX_REFERENCES: usize = 5;

#[derive(Clone, Debug)]
pub struct ImageRequest {
    pub prompt: String,
    /// data: URLs of the images to edit; empty generates from the prompt alone.
    pub references: Vec<String>,
}

#[derive(Debug)]
pub struct GeneratedImage {
    /// A PNG.
    pub bytes: Vec<u8>,
    pub size: Option<String>,
    /// 1 means the first account served it; more means exhausted accounts were skipped.
    pub accounts_tried: usize,
}

impl ImageRequest {
    fn body(&self) -> Value {
        // Same as the Codex client. Live probe (12-23): this route ignores size, output_format and
        // output_compression and always returns a PNG; the prompt decides the shape.
        let mut body =
            json!({"model": MODEL, "prompt": self.prompt, "background": "opaque", "quality": "auto", "size": "auto"});
        if !self.references.is_empty() {
            body["images"] = self.references.iter().map(|url| json!({"image_url": url})).collect();
        }
        body
    }
}

impl ChatGptSession {
    /// Generate one image, moving on to the next configured account when one has no image quota.
    pub async fn generate_image(
        &self,
        request: &ImageRequest,
        cancel: &CancellationToken,
    ) -> Result<GeneratedImage, ProviderError> {
        let side = &Side {
            what: "image",
            purpose: "generate an image",
            timeout: TIMEOUT,
            max_response_bytes: MAX_RESPONSE_BYTES,
            cooldowns: &self.image_cooldowns,
        };
        let url =
            &format!("{}/{}", native::IMAGES_URL, if request.references.is_empty() { "generations" } else { "edits" });
        let body = &RequestBody::new(&request.body());
        let ((bytes, size), accounts_tried) = self
            .on_some_account(side, cancel, |account| async move {
                let answer = self.post_beside_chat(side, &account, url, body, cancel).await?;
                let bytes = answer["data"][0]["b64_json"]
                    .as_str()
                    .and_then(|data| STANDARD.decode(data).ok())
                    .filter(|bytes| !bytes.is_empty())
                    .ok_or_else(|| malformed(side, "has no image"))?;
                Ok((bytes, answer["size"].as_str().map(str::to_owned)))
            })
            .await?;
        Ok(GeneratedImage { bytes, size, accounts_tried })
    }
}
