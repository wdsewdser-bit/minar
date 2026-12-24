//! Rows that several test files need and that production code writes outside this crate.

use harness_store::Store;
use harness_types::DeviceId;

/// A paired device. The pairing code in harness-server-core writes the real ones.
pub fn insert_device(store: &Store, id: &str) -> DeviceId {
    let device = id.to_owned();
    store
        .write_with(move |tx, _| {
            tx.execute(
                "INSERT INTO device (id, label, client_kind, token_hash, scopes_json, created_at_ms)
                 VALUES (?1, ?1, 'native', ?1, '[]', 1)",
                [&device],
            )?;
            Ok(())
        })
        .expect("insert device");
    DeviceId::new(id)
}
