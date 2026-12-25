//! Provider catalog, connectivity and model capabilities.

mod agy_models;
mod assemble;
mod claude_models;
mod cli_probe;
mod config;
mod inspect;

pub use agy_models::{
    agy_login_reason, agy_model, discover_agy_models, is_agy_family_model, merge_agy_models, parse_agy_models_output,
};
pub use assemble::{assemble_with_images, assemble_with_key};
pub use claude_models::{discovered_claude_models, merge_claude_models};
pub use config::ProviderConfig;
pub use inspect::{extract_api_model_capabilities, inspect_with_key, models_url};

pub use crate::capabilities::{CLAUDE_FALLBACK, CLAUDE_KNOWN_AVAILABLE};

#[cfg(test)]
mod tests;
