//! The integration tests of this crate in one program: a program per file links the whole crate again each time.
//! They start the real binary or a server in this process, always with a home directory of their own.

mod backup_verify;
mod client;
mod end_to_end;
mod hot_deploy;
#[cfg(windows)]
mod hot_keeper;
mod lan;
mod live;
mod serve;
mod sessions;
mod support;
