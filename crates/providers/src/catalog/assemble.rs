//! From a configuration to the adapter of its API.

use std::sync::Arc;

use super::config::ProviderConfig;
use crate::{
    AnthropicConfig, AnthropicProvider, ChatCompletionsConfig, ChatCompletionsProvider, RequestProvider,
    ResponsesProvider,
};

pub fn assemble_with_key(p: &ProviderConfig, key: String) -> Option<Arc<dyn RequestProvider>> {
    assemble_with_images(p, key, None)
}

/// Assemble a native adapter; pass the store-backed resolver so image blobs can be sent.
pub fn assemble_with_images(
    p: &ProviderConfig,
    key: String,
    images: Option<Arc<dyn crate::ImageResolver>>,
) -> Option<Arc<dyn RequestProvider>> {
    match p.kind.as_str() {
        "anthropic" => {
            let mut c = AnthropicConfig::default();
            c.base_url = p.base_url.clone();
            c.api_key = Some(key);
            c.extra_body = p.extra_body_set();
            let mut a = AnthropicProvider::new(c);
            if let Some(r) = images {
                a = a.with_image_resolver(r);
            }
            Some(Arc::new(a))
        }
        "responses" => {
            let mut a = ResponsesProvider::new(p.responses_config(key));
            if let Some(r) = images {
                a = a.with_image_resolver(r);
            }
            Some(Arc::new(a))
        }
        "chat_completions" | "deepseek" => {
            let mut c =
                if p.kind == "deepseek" { ChatCompletionsConfig::deepseek() } else { ChatCompletionsConfig::openai() };
            c.base_url = p.base_url.clone();
            c.api_key = Some(key);
            c.extra_body = p.extra_body_set();
            let mut a = ChatCompletionsProvider::new(c);
            if let Some(r) = images {
                a = a.with_image_resolver(r);
            }
            Some(Arc::new(a))
        }
        _ => None,
    }
}
