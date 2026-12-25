//! Commands and daemons as trees of processes: how they end, and what is reported of them.

mod commands;
mod daemons;
mod support;
#[cfg(windows)]
mod windows;
