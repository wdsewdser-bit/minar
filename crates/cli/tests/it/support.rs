//! Helpers that several tests use.

mod fake_model;
mod free_port;
mod rpc;
mod server;

pub use fake_model::FakeModel;
pub use free_port::free_port;
pub use rpc::{cmd_env, connect_ws, http_raw, pair_web, rpc_call, rpc_result, WsConn};
pub use server::TestServer;

/// Ends the program with the test, also when an assertion fails.
pub struct ChildGuard(pub std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
