//! The file tools as a session calls them: reading, searching, changing, the journal of the changes and the check that
//! follows them.

mod encoding;
mod images;
mod journal;
#[cfg(unix)]
mod modes;
mod patch;
mod paths;
mod preflight;
mod read;
mod search;
mod support;
mod write;
