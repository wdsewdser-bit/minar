use harness_store::{
    attachments::{claim_in_tx, validate_upload, UNCLAIMED_TTL_MS},
    delete_session_in_tx, Store, StoreConfig, INLINE_BLOB_THRESHOLD,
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
    store.cleanup_deleted_session_files(result.files_to_delete);
    assert!(store.get_blob(&a.blob.blake3).unwrap().is_none());
    assert!(!b.path(&store).exists());
}
#[test]
fn session_cleanup_keeps_blob_reuploaded_after_delete_commit() {
    let (dir, store) = fixture();
    let bytes = vec![b'x'; INLINE_BLOB_THRESHOLD + 1];
    let original = store
        .put_attachment("a", "att_a", "x.bin", "application/octet-stream", &bytes, 1000)
        .unwrap();
    let hash = original.blob.blake3;
    let path = dir.path().join("blobs").join(&hash);
    let result = store
        .write_with(|tx, root| delete_session_in_tx(tx, root, "a", None))
        .unwrap();
    assert_eq!(result.deleted_blobs, 1);
    assert!(store.get_blob_meta(&hash).unwrap().is_none());
    assert!(path.is_file());

    // Force the upload to commit between the deletion commit and the cleanup.
    let uploaded = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                store.put_attachment("b", "att_b", "x.bin", "application/octet-stream", &bytes, 1001)
                    .unwrap()
            })
            .join()
            .unwrap()
    });
    assert_eq!(uploaded.blob.blake3, hash);

    store.cleanup_deleted_session_files(result.files_to_delete);
    assert!(path.is_file());
    let attachment = store.attachment("b", "att_b").unwrap().unwrap();
    assert_eq!(attachment.blob.blake3, hash);
    assert_eq!(store.get_blob(&attachment.blob.blake3).unwrap().unwrap(), bytes);
}

#[test]
fn unclaimed_unique_blob_is_collected() {
    let (_dir, store) = fixture();
    let a = store
        .put_attachment("a", "att_a", "a.txt", "text/plain", b"unique", 0)
        .unwrap();
    store.expire_attachments(UNCLAIMED_TTL_MS).unwrap();
    assert!(store.get_blob(&a.blob.blake3).unwrap().is_none());
}

#[test]
fn unclaimed_unique_external_blob_is_collected() {
    let (dir, store) = fixture();
    let bytes = vec![b'x'; INLINE_BLOB_THRESHOLD + 1];
    let a = store
        .put_attachment("a", "att_a", "x.bin", "application/octet-stream", &bytes, 0)
        .unwrap();
    let path = dir.path().join("blobs").join(&a.blob.blake3);
    assert!(path.is_file());
    store.expire_attachments(UNCLAIMED_TTL_MS).unwrap();
    assert!(store.get_blob(&a.blob.blake3).unwrap().is_none());
    assert!(!path.exists());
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

#[test]
fn tool_images_do_not_consume_user_upload_quota() {
    let (_dir, store) = fixture();
    let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
    png.extend_from_slice(&[0, 0, 0, 13, b'I', b'H', b'D', b'R']);
    png.extend_from_slice(&1u32.to_be_bytes());
    png.extend_from_slice(&1u32.to_be_bytes());
    let blob = store.put_blob(&png, "image/png").unwrap();
    // Simulate a long-running session with 210 agent tool screenshots (`att_tool_*`).
    store
        .write_with(move |tx, _| {
            for i in 0..210 {
                let id = format!("att_tool_{i:064x}");
                tx.execute(
                    "INSERT INTO attachment(id,session_id,blob_hash,name,media_type,bytes,created_at_ms,claimed) VALUES(?1,'a',?2,'screenshot','image/png',?3,100,1)",
                    (&id, &blob.blake3, 2 * 1024 * 1024i64),
                )?;
            }
            Ok(())
        })
        .unwrap();
    // User upload must still succeed because tool screenshots do not count toward user upload quota.
    let uploaded = store
        .put_attachment("a", "att_user_1", "image.png", "image/png", &png, 200)
        .unwrap();
    assert_eq!(uploaded.id, "att_user_1");
}
