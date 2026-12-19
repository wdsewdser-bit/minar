//! Core server primitives extracted from `harness-server` for parallel workspace compilation:
//! error/admission types, authentication, LAN discovery, message projection, web overlay, and system health.

pub mod auth;
pub mod error;
pub mod lan;
pub mod message_projection;
pub mod prefetch_contract;
pub mod system_health;
pub mod text_decode;
pub mod web_release;

pub use error::{
    backend_build_commit, blocking, draining_response, harness_home, set_backend_build_commit,
    Error, HotPermit, HotWriteGate, Ingress, Result, HOLDS_HOT_PERMIT,
};
