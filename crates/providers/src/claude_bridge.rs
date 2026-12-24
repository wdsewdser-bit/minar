//! Claude official subscription bridge controller (`claude-bridge`, W13b).
//!
//! Drives the W13a stdio Node bridge (`bridge/claude/main.mjs`), which wraps
//! `@anthropic-ai/claude-agent-sdk` `query()` (primary) and official `claude` CLI (fallback).
//! Supports startup self-check with explicit degradation (never silent), `resumeSessionAt` rewind,
//! Idle-boundary transcript thinking tail-strip, and cross-turn session continuation.

mod bridge;
mod config;
mod process;
mod protocol;
mod rewind;
mod session;
#[cfg(test)]
mod tests;

pub use bridge::*;
pub use config::*;
pub use process::*;
pub use protocol::*;
pub use session::*;
