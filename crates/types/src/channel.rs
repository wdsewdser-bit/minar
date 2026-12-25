//! The way a request takes to its model. The user configures the kind of a provider. Claude and AGY have two channels
//! each, and a switch of the machine or of the session chooses between them.

use crate::{is_agy_kind, is_claude_kind};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    /// Claude through the Agent SDK.
    ClaudeSdk,
    /// Claude through its command line in a terminal.
    ClaudeInteractive,
    /// The command line of AGY.
    AgyCli,
    /// The service behind the command line of AGY. The requests are ours.
    AgyGateway,
    /// The Messages API of Anthropic.
    Anthropic,
    /// The Responses API of OpenAI.
    Responses,
    /// The Chat Completions API, which many services offer.
    Chat,
    /// The Responses API with a ChatGPT subscription.
    ChatGpt,
}

/// Which of their two channels Claude and AGY use.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChannelSwitches {
    pub claude_interactive: bool,
    pub agy_gateway: bool,
}

/// When a message that arrives during a turn reaches the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputBoundary {
    /// With the next request of the actor, which calls the tools itself.
    Api,
    /// After the current batch of tools: the run ends there, and a new one goes on.
    ClaudeSdk,
    /// With the next turn.
    NextTurn,
}

/// Who can open a new context window, and when.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowMode {
    /// The actor, also inside a turn: between two of its own steps, or after it has ended the step of a client.
    Actor,
    /// The bridge of the Claude SDK, also inside a turn.
    ClaudeSdk,
    /// The actor, but only between two turns.
    BetweenTurns,
}

/// Where the model can get an image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageDelivery {
    /// In a message of the user and in the result of a tool.
    Everywhere,
    /// Only in the result of a tool.
    ToolResults,
    Nowhere,
}

/// The account whose limits a request uses up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotaSource {
    Claude,
    ChatGpt,
    Agy,
    /// An API key: every token has a price, and there is no window that fills up.
    Metered,
}

impl ChannelKind {
    /// The channel for a kind of provider. A kind that is not known counts as a service with the Chat Completions API.
    pub fn of(kind: &str, switches: ChannelSwitches) -> Self {
        match kind {
            kind if is_claude_kind(kind) && switches.claude_interactive => Self::ClaudeInteractive,
            kind if is_claude_kind(kind) => Self::ClaudeSdk,
            kind if is_agy_kind(kind) && switches.agy_gateway => Self::AgyGateway,
            kind if is_agy_kind(kind) => Self::AgyCli,
            "anthropic" => Self::Anthropic,
            "responses" => Self::Responses,
            "chatgpt" => Self::ChatGpt,
            _ => Self::Chat,
        }
    }

    pub fn is_claude(self) -> bool {
        matches!(self, Self::ClaudeSdk | Self::ClaudeInteractive)
    }

    pub fn is_agy(self) -> bool {
        matches!(self, Self::AgyCli | Self::AgyGateway)
    }

    /// Whether the model lives in a program that calls the tools itself. On the other channels the actor calls them.
    pub fn calls_tools_itself(self) -> bool {
        matches!(self, Self::ClaudeSdk | Self::ClaudeInteractive | Self::AgyCli)
    }

    pub fn input_boundary(self) -> InputBoundary {
        match self {
            Self::ClaudeSdk => InputBoundary::ClaudeSdk,
            Self::ClaudeInteractive | Self::AgyCli => InputBoundary::NextTurn,
            Self::AgyGateway | Self::Anthropic | Self::Responses | Self::Chat | Self::ChatGpt => InputBoundary::Api,
        }
    }

    /// `in_turn`: whether the session lets the window of a running turn change.
    pub fn window_mode(self, in_turn: bool) -> WindowMode {
        match self {
            _ if !in_turn => WindowMode::BetweenTurns,
            Self::ClaudeSdk => WindowMode::ClaudeSdk,
            _ => WindowMode::Actor,
        }
    }

    /// What the channel can carry. Whether the model sees images is a question of its own.
    pub fn image_delivery(self) -> ImageDelivery {
        match self {
            Self::AgyCli => ImageDelivery::Nowhere,
            Self::ClaudeInteractive => ImageDelivery::ToolResults,
            _ => ImageDelivery::Everywhere,
        }
    }

    pub fn quota_source(self) -> QuotaSource {
        match self {
            Self::ClaudeSdk | Self::ClaudeInteractive => QuotaSource::Claude,
            Self::AgyCli | Self::AgyGateway => QuotaSource::Agy,
            Self::ChatGpt => QuotaSource::ChatGpt,
            Self::Anthropic | Self::Responses | Self::Chat => QuotaSource::Metered,
        }
    }

    /// How long the service keeps a prompt cache when nothing says more.
    pub fn default_cache_ttl_secs(self) -> u64 {
        match self.quota_source() {
            QuotaSource::Claude | QuotaSource::ChatGpt => 3600,
            QuotaSource::Agy | QuotaSource::Metered => 300,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switches_choose_only_between_the_channels_of_claude_and_of_agy() {
        let (off, on) = (ChannelSwitches::default(), ChannelSwitches { claude_interactive: true, agy_gateway: true });
        for (kind, usual, switched) in [
            ("claude", ChannelKind::ClaudeSdk, ChannelKind::ClaudeInteractive),
            ("claude-bridge", ChannelKind::ClaudeSdk, ChannelKind::ClaudeInteractive),
            ("agy", ChannelKind::AgyCli, ChannelKind::AgyGateway),
            ("agy-bridge", ChannelKind::AgyCli, ChannelKind::AgyGateway),
            ("anthropic", ChannelKind::Anthropic, ChannelKind::Anthropic),
            ("responses", ChannelKind::Responses, ChannelKind::Responses),
            ("chat_completions", ChannelKind::Chat, ChannelKind::Chat),
            ("deepseek", ChannelKind::Chat, ChannelKind::Chat),
            ("chatgpt", ChannelKind::ChatGpt, ChannelKind::ChatGpt),
            ("a service of tomorrow", ChannelKind::Chat, ChannelKind::Chat),
        ] {
            assert_eq!((ChannelKind::of(kind, off), ChannelKind::of(kind, on)), (usual, switched), "{kind}");
        }
    }
}
