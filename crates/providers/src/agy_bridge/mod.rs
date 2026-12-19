//! AGY official CLI bridge (`agy-bridge`), agent.md lifecycle, dual-bucket quota, and Steer/Cancel (W14).
//!
//! 只走官方 `agy` CLI（stdin/stdout stream-json），不使用 `agy acp`，不抓包/反代。

#[path = "../agy_resident.rs"]
mod resident;
pub use resident::*;
#[path = "../agy_resident_stream.rs"]
mod resident_stream;
pub use resident_stream::{ResidentStdin, SpawnedAgyResident};

mod bridge;
mod config;
mod process;
mod protocol;

pub use bridge::*;
pub use config::*;
pub use process::*;
pub use protocol::*;
use config::user_home_dir;
use bridge::AgySessionState;
use protocol::is_rate_limit_text;
