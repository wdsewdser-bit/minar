//! Answers of the native channels that the keeper process holds, so that the server can be replaced meanwhile.
//!
//! The keeper owns the upstream connection and buffers the raw bytes. The server decodes them and records how many it
//! has read. When a new server process takes over, it decodes the first `cut_offset` bytes again without showing the
//! events and goes on from there: no event is lost or repeated, and the handoff carries no credentials.

mod handoff;
mod hub;
mod model_stream;
mod open;
mod protocol;

use harness_types::ModelEvent;

pub use handoff::{
    current_native_stream_context, with_native_stream_context, NativeStreamContext, NativeStreamHandoff,
    NativeStreamTracker,
};
pub use hub::{GenRefHooks, HttpStreamHub, MAX_REPLAY_BUFFER_BYTES};
pub use open::{open_keeper_model_stream, resume_keeper_model_stream};
pub use protocol::{
    KeeperAgyGatewayClient, KeeperAgyGatewayInfo, KeeperHttpClient, KeeperHttpFrame, KeeperHttpOpen, NativeDecoderSpec,
};

pub const NATIVE_KEEPER_BACKEND: &str = "native-keeper";
pub const KEEPER_FENCE_KIND: &str = "keeper_fence";

pub(crate) fn is_loopback_url(url: &str) -> bool {
    reqwest::Url::parse(url.trim())
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]"))
}

fn is_keeper_fence_event(ev: &ModelEvent) -> bool {
    matches!(
        ev,
        ModelEvent::NativeItemCaptured { item }
            if item.backend == NATIVE_KEEPER_BACKEND && item.kind == KEEPER_FENCE_KIND
    )
}

#[cfg(test)]
mod tests;
