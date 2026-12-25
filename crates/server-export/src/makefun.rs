//! The record of a session for the contest site make.fun: what the site's kit wants to see of the work.

/// A session as an ATIF trajectory, from the events of the store.
pub mod atif;
/// A session of the Claude Agent SDK as an ATIF trajectory, from its transcript.
pub mod claude;
/// The tool `h.makefun_deliver`: redact, pack, check and hand in.
pub mod deliver;
