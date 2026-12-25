//! Tier, feature, and per-session model settings and updates.

use super::*;

mod features;
mod tiers;
mod update;

pub(super) use tiers::{
    parse_thinking, parse_tier, thinking_to_str, tier_target, tier_to_str, ultra_default_tiers, write_tier_in_tx,
};
pub(super) use update::{known_policy, parse_session_selector, require_policy_scope};

#[cfg(test)]
mod tests;
