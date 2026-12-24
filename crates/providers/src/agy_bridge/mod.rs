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

use bridge::AgySessionState;
pub use bridge::*;
use config::user_home_dir;
pub use config::*;
pub use process::*;
use protocol::is_rate_limit_text;
pub use protocol::*;
