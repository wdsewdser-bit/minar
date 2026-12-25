//! A command in a Job Object. When the system refuses that, its descendants are found in the process list.

use super::*;

mod event;
mod job;
mod pipe;
mod spawn;
mod tree;
mod wait;

pub(crate) use event::{wait_process_or_stop_event, WinEvent};
pub use job::JobObject;
pub(super) use pipe::cancel_io;
pub use pipe::read_available;
pub use spawn::spawn_in_job;
pub(crate) use spawn::spawn_in_job_with_breakaway;
pub(super) use spawn::spawn_tree;
pub(crate) use spawn::spawn_tree_with_hooks;
pub(crate) use tree::process_creation_time;
pub use tree::{is_process_alive, terminate_process_tree_toolhelp};
pub(crate) use wait::bounded_wait_child;
pub(super) use wait::wait_for_end;
