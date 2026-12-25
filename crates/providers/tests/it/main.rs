//! The integration tests of this crate in one program: a program per file links the whole crate again each time.

mod agy_bridge;
mod agy_resident;
mod agy_usage;
mod chatgpt_auth;
mod chatgpt_http;
mod claude_bridge;
mod claude_text_deltas;
mod live_agy_gateway;
mod live_native_apis;
mod output_limit;
mod recorded_streams;
mod stream_decoding;
mod support;
mod tool_images;
mod wire_snapshots;
