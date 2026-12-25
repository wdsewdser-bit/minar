//! A server without a runtime, and its administrator.

use crate::{
    auth::{self, Allowlist, Device},
    Server,
};
use harness_store::{Store, StoreConfig};

pub(super) fn server() -> (tempfile::TempDir, Server, Device) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(StoreConfig::new(dir.path())).unwrap();
    let server = Server::new(store, Allowlist::new(vec!["localhost".into()], vec![]).unwrap()).unwrap();
    let key = auth::random_secret().unwrap();
    server.auth.bootstrap(&key, auth::now_ms()).unwrap();
    let admin = server.auth.by_token(&key, auth::now_ms()).unwrap();
    (dir, server, admin)
}
