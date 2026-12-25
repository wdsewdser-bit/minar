//! Helpers that several tests use.

mod chat;
mod client;
mod fake_model;
mod free_port;
mod http_model;
mod program;
mod rpc;
mod server;

pub use chat::{gseq, Chat};
pub use client::Client;
pub use fake_model::FakeModel;
pub use free_port::free_port;
pub use http_model::http_model;
pub use program::Program;
pub use rpc::{
    cmd_env, command, connect_token, connect_ws, hello, http_raw, local, pair_web, rpc_call, rpc_result, WsConn,
};
pub use server::TestServer;

/// Ends the program and what it started with the test, also when an assertion fails.
pub struct ChildGuard(pub std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        // The number of a program that has ended may belong to another one.
        if matches!(self.0.try_wait(), Ok(None)) {
            harness_process::kill_process_tree(self.0.id());
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
