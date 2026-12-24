use super::*;

#[test]
fn pairing_window_is_bounded_and_reopens_without_timers() {
    let mut attempts = PairAttempts::default();
    for now in 0..12 {
        assert!(attempts.admit(now));
    }
    assert!(!attempts.admit(59_999));
    assert!(attempts.admit(60_000));
    assert!(!attempts.admit(60_000));
    assert!(attempts.admit(60_001));
    assert_eq!(attempts.0.len(), 12);
}

#[test]
fn typed_pair_codes_map_confusable_letters_to_digits() {
    assert_eq!(canonical_pair_code("IOAO-BLCO").as_deref(), Some("10A0B1C0"));
    assert_eq!(canonical_pair_code("ioao blco").as_deref(), Some("10A0B1C0"));
    assert_eq!(canonical_pair_code("UUUU-UUUU"), None);
}

#[test]
fn secrets_are_equal_only_with_the_same_bytes() {
    assert!(constant_time_eq(b"secret123", b"secret123"));
    assert!(!constant_time_eq(b"secret123", b"secret124"));
    assert!(!constant_time_eq(b"short", b"longer"));
    assert!(constant_time_eq_opt(Some("abc"), "abc"));
    assert!(!constant_time_eq_opt(None, "abc"));
}

#[test]
fn a_connection_that_is_gone_no_longer_counts() {
    let dir = tempfile::tempdir().unwrap();
    let auth = Auth::new(Store::open(harness_store::StoreConfig::new(dir.path())).unwrap());
    auth.bootstrap(&"a".repeat(64), now_ms()).unwrap();
    let admin = auth.local_admin().unwrap();
    let connection = auth.watch(&admin);
    assert_eq!(auth.connection_count(&admin), 1);
    drop(connection);
    auth.prune_disconnected(&admin.id);
    assert_eq!(auth.connection_count(&admin), 0);
}
