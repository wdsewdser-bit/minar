//! A provider the owner added.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ResponsesConfig;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub id: String,
    pub kind: String,
    pub base_url: String,
    #[serde(default)]
    pub api_key_env: String,
    #[serde(default)]
    pub models: Vec<String>,
    /// Manually added model ids, kept apart from discovered `models`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_models: Vec<String>,
    /// Channel-level custom request body (JSON object).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_body: Option<Value>,
    /// Per-model custom request body; wins over channel.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub model_extra_body: std::collections::BTreeMap<String, Value>,
    /// When false, /models is never called; runtime models are custom_models + configured models only.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub discover_models: bool,
}

fn default_true() -> bool {
    true
}

fn is_true(v: &bool) -> bool {
    *v
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            kind: String::new(),
            base_url: String::new(),
            api_key_env: String::new(),
            models: Vec::new(),
            custom_models: Vec::new(),
            extra_body: None,
            model_extra_body: Default::default(),
            discover_models: true,
        }
    }
}

impl ProviderConfig {
    pub fn extra_body_set(&self) -> crate::extra_body::ExtraBody {
        crate::extra_body::ExtraBody::new(self.extra_body.clone(), self.model_extra_body.clone())
    }

    /// Save-time validation of the custom-model fields (kinds that accept them only).
    pub fn validate_custom(&self) -> bool {
        use crate::extra_body::{valid_model_id, validate_body};
        self.custom_models.iter().all(|m| valid_model_id(m))
            && self.model_extra_body.keys().all(|m| valid_model_id(m))
            && self.extra_body.iter().chain(self.model_extra_body.values()).all(validate_body)
    }

    /// Discovered/configured models plus manual ones, stable order, no duplicates.
    pub fn with_custom_models(&self, models: &[String]) -> Vec<String> {
        let mut out = models.to_vec();
        for m in &self.custom_models {
            if !out.contains(m) {
                out.push(m.clone());
            }
        }
        out
    }

    pub fn same_origin(&self, other: &Self) -> bool {
        match (reqwest::Url::parse(&self.base_url), reqwest::Url::parse(&other.base_url)) {
            (Ok(a), Ok(b)) => a.origin() == b.origin(),
            _ => false,
        }
    }

    /// The stable developer prefix is on unless the server process sets the variable to 0;
    /// this is not a saved provider field.
    pub fn responses_config(&self, api_key: String) -> ResponsesConfig {
        let enabled = std::env::var("HARNESS_OPENAI_STABLE_DEVELOPER_PREFIX").map_or(true, |value| value.trim() != "0");
        self.responses_config_with_opt_in(api_key, enabled)
    }

    pub(super) fn responses_config_with_opt_in(&self, api_key: String, enabled: bool) -> ResponsesConfig {
        ResponsesConfig {
            base_url: self.base_url.clone(),
            api_key: Some(api_key),
            stable_developer_prefix: enabled
                && self.kind == "responses"
                && self.id != "chatgpt"
                && crate::endpoint::is_openai_api(&self.base_url),
            extra_body: self.extra_body_set(),
            ..ResponsesConfig::default()
        }
    }
}
