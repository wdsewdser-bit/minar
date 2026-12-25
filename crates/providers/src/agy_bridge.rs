//! The bridge to the official `agy` command line: `agent.md` lifecycle, the two quota buckets, steering and cancelling.
//!
//! It only talks to the CLI itself (stream-json on stdin and stdout), never to `agy acp`.

mod bridge;
mod config;
mod process;
mod protocol;
mod resident;
mod transcript;

use bridge::AgySessionState;
pub use bridge::*;
pub use config::*;
pub use process::*;
pub use protocol::*;
pub use resident::{ResidentStdin, SpawnedAgyResident};
pub use transcript::transcript_file_path;
