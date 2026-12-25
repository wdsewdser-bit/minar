//! A new release takes over while the model works: a keeper, two servers one after the other, the real bridge with the
//! real SDK, and a model that plays a script (hot_deploy/provider.mjs). Every test has a home directory of its own.
//!
//! cargo test --locked -p harness-cli --test it -- --ignored hot_deploy:: --test-threads=2

mod children;
mod commands;
mod daemons;
mod records;
mod rig;
mod turns;

/// The first message of the user. The script says what the model does with it.
const PROMPT: &str = "Test the offered deploy, then read fixture.txt.";
