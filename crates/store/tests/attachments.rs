use harness_store::{
    attachments::{claim_in_tx, validate_upload, UNCLAIMED_TTL_MS},
    delete_session_in_tx, remove_blob_files, Store, StoreConfig,
};
use harness_types::WorkspaceId;
fn fixture() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = StoreConfig::new(dir.path());
    cfg.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let store = Store::open(cfg).unwrap();
    store
        .create_workspace(WorkspaceId::new("w"), "/tmp/w", "/tmp/w", 0)
        .unwrap();
    store.write_with(|tx,_|{for sid in ["a","b"]{tx.execute("INSERT INTO stream(id,kind,last_seq) VALUES (?1,'session',0)",[sid])?;tx.execute("INSERT INTO session(id,workspace_id,title,baseline_tier,active_tier,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms) VALUES (?1,'w','test','med','med','mock','m','{}','{}','{}','idle',0,0)",[sid])?;}Ok(())}).unwrap();
    (dir, store)
}
#[test]
fn claimed_files_survive_reopen_and_ttl() {
    let (dir, store) = fixture();
    let a = store
        .put_attachment(
            "a",
            "att_a",
            "notes.txt",
            "text/plain",
            b"attachment contents",
            1000,
        )
        .unwrap();
    let path = a.path(&store);
    assert_eq!(std::fs::read(&path).unwrap(), b"attachment contents");
    assert!(store.attachment("b", "att_a").unwrap().is_none());
    store
        .write_with(|tx, _| claim_in_tx(tx, "a", &["att_a".into()]))
        .unwrap();
    store.flush().unwrap();
    drop(store);
    let store = Store::open(StoreConfig::new(dir.path())).unwrap();
    store
        .expire_attachments(1000 + UNCLAIMED_TTL_MS + 1)
        .unwrap();
    let restored = store.attachment("a", "att_a").unwrap().unwrap();
    assert_eq!(restored.blob, a.blob);
    assert!(restored.claimed);
    assert!(path.exists());
    assert_eq!(
        store.get_blob(&a.blob.blake3).unwrap().unwrap(),
        b"attachment contents"
    );
}
#[test]
fn expiry_and_session_delete_protect_shared_blob_references() {
    let (_dir, store) = fixture();
    let bytes = vec![b'x'; 40000];
    let a = store
        .put_attachment(
            "a",
            "att_a",
            "x.bin",
            "application/octet-stream",
            &bytes,
            1000,
        )
        .unwrap();
    let b = store
        .put_attachment(
            "b",
            "att_b",
            "x.bin",
            "application/octet-stream",
            &bytes,
            1001,
        )
        .unwrap();
    store
        .write_with(|tx, _| claim_in_tx(tx, "b", &["att_b".into()]))
        .unwrap();
    store.expire_attachments(1000 + UNCLAIMED_TTL_MS).unwrap();
    assert!(store.attachment("a", "att_a").unwrap().is_none());
    assert!(!a.path(&store).exists());
    assert!(store.get_blob(&a.blob.blake3).unwrap().is_some());
    assert!(b.path(&store).exists());
    let root = store.root_dir().to_owned();
    let result = store
        .write_with(move |tx, _| delete_session_in_tx(tx, &root, "b", None))
        .unwrap();
    remove_blob_files(&result.blob_files_to_delete);
    assert!(store.get_blob(&a.blob.blake3).unwrap().is_none());
    assert!(!b.path(&store).exists());
}
#[test]
fn unclaimed_unique_blob_is_collected() {
    let (_dir, s) = fixture();
    let a = s
        .put_attachment("a", "att_a", "a.txt", "text/plain", b"unique", 0)
        .unwrap();
    s.expire_attachments(UNCLAIMED_TTL_MS).unwrap();
    assert!(s.get_blob(&a.blob.blake3).unwrap().is_none());
}
#[test]
fn invalid_mime_sizes_and_paths_fail_closed() {
    for (name, mime, data) in [
        ("../x", "text/plain", b"x".as_slice()),
        ("x.svg", "image/svg+xml", b"<svg/>"),
        ("x.png", "image/png", b"not png"),
        ("x", "text/plain", b""),
    ] {
        assert!(validate_upload(name, mime, data).is_err());
    }
    assert!(validate_upload("x", "image/png", &vec![0; 5 * 1024 * 1024 + 1]).is_err());
    assert!(validate_upload("x", "text/plain", &vec![0; 20 * 1024 * 1024 + 1]).is_err());
}
