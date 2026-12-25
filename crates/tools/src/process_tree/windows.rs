//! A command in a Job Object. When the system refuses that, its descendants are found in the process list.

use super::*;

mod event;
mod job;
mod pipe;
mod run;
mod spawn;
mod tree;

pub(crate) use event::{open_process_sync_handle, wait_process_or_stop_event, WinEvent};
pub use job::JobObject;
pub use pipe::read_available;
use pipe::PipeReaderHandle;
pub use run::run_command_in_job;
pub(crate) use run::{bounded_wait_child, spawn_reaper_thread};
pub(crate) use spawn::spawn_in_job_with_breakaway;
use spawn::spawn_tree;
pub use spawn::{spawn_in_job, spawn_tree_with_hooks};
pub(crate) use tree::process_creation_time;
pub use tree::{is_process_alive, terminate_process_tree_toolhelp};
