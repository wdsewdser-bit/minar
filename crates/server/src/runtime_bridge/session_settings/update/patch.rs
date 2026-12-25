//! What one session.update request wants to change.

use super::*;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use std::collections::BTreeMap;

/// The event of an update hands the JSON of the request to the clients. A value that would change nothing has to be
/// refused for that reason: they would show a state that does not exist.
#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct SessionPatch {
    #[serde(deserialize_with = "present")]
    pub title: Option<String>,
    #[serde(deserialize_with = "present")]
    pub baseline_tier: Option<Tier>,
    /// `Some(None)` goes back to the model of the tier.
    #[serde(deserialize_with = "present")]
    pub explicit_model: Option<Option<String>>,
    /// `Some(None)` goes back to the thinking level of the tier.
    #[serde(deserialize_with = "present")]
    pub thinking: Option<Option<ThinkingLevel>>,
    #[serde(deserialize_with = "present")]
    pub auto_tier_selection: Option<AutoSelection>,
    #[serde(deserialize_with = "present")]
    pub features_patch: Option<HarnessFeaturesPatch>,
    #[serde(deserialize_with = "present")]
    pub policy_id: Option<String>,
    #[serde(deserialize_with = "present")]
    pub ultra: Option<bool>,
    #[serde(deserialize_with = "present")]
    pub archived: Option<bool>,
    /// `Some(None)` takes the rule back.
    #[serde(deserialize_with = "confirmed_rule")]
    pub session_constraint: Option<Option<String>>,
    #[serde(flatten)]
    unknown: BTreeMap<String, Value>,
}

/// A field that is there holds a value of its type: `null` counts only where the type knows it.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(field: D) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(field).map(Some)
}

fn confirmed_rule<'de, D: Deserializer<'de>>(field: D) -> std::result::Result<Option<Option<String>>, D::Error> {
    session_constraint::parse_patch(&Value::deserialize(field)?).map(Some).map_err(D::Error::custom)
}

impl SessionPatch {
    pub fn parse(raw: &Value) -> Result<Self> {
        let patch = Self::deserialize(raw)?;
        if !patch.unknown.is_empty() {
            return Err(Error::rpc(-32019, "PATCH_FIELD_UNSUPPORTED"));
        }
        // The user confirms a rule by itself. Nothing else may come along with the confirmation.
        let rule_and_more =
            patch.session_constraint.is_some() && raw.as_object().is_some_and(|fields| fields.len() > 1);
        let empty_model = patch.explicit_model.as_ref().is_some_and(|model| model.as_deref() == Some(""));
        if rule_and_more || empty_model {
            return Err(Error::invalid());
        }
        patch.policy_id.as_deref().map(known_policy).transpose()?;
        Ok(patch)
    }

    /// Whether the session gets another model or another thinking level.
    pub fn chooses_model(&self) -> bool {
        self.baseline_tier.is_some() || self.explicit_model.is_some() || self.thinking.is_some()
    }

    pub fn require_scope(&self, device: &Device) -> Result<()> {
        if self.session_constraint.is_some() {
            // A device that only reads or sends cannot turn a text into a standing rule.
            device.require(harness_types::DeviceScope::Send)?;
            device.require(harness_types::DeviceScope::Manage)?;
        }
        require_policy_scope(device, self.policy_id.as_deref())
    }
}
