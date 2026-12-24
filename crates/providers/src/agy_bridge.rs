//! The bridge to the official `agy` command line: `agent.md` lifecycle, the two quota buckets, steering and cancelling.
//!
//! It only talks to the CLI itself (stream-json on stdin and stdout), never to `agy acp`.

mod bridge;
mod config;
mod process;
mod protocol;
mod resident;
mod resident_stream;

use bridge::AgySessionState;
pub use bridge::*;
pub use config::*;
pub use process::*;
use protocol::is_rate_limit_text;
pub use protocol::*;
pub use resident::*;
pub use resident_stream::{ResidentStdin, SpawnedAgyResident};
