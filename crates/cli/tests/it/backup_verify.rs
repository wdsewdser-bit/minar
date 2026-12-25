//! Invoke the shipped binary with synthetic isolated copies only.
use harness_context::HandoffReason;
use harness_runtime::{execute_store_skeletal_handoff, ContextAssemblyConfig, TowerEngine};
use harness_store::{CreateSessionRequest, Store, StoreConfig};
use harness_types::{EventId, HarnessFeatures, SessionId, Tier, WorkspaceId};
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

const SID: &str = "private-session";
const OTHER: &str = "private-other";

struct Snapshot {
    _dir: tempfile::TempDir,
    db: PathBuf,
    own: PathBuf,
    other: PathBuf,
}
fn snapshot(n: usize, alter: impl FnOnce(&Store)) -> Snapshot {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("私有 #1").join("data");
    fs::create_dir_all(&data).unwrap();
    let mut cfg = StoreConfig::new(&data);
    cfg.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let store = Store::open(cfg).unwrap();
    store
        .write_with(|tx, _| {
            tx.execute(
                "INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES('ws','private-path','key',1)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let features = HarnessFeatures::default();
    let mut paths = Vec::new();
    for (sid, letter) in [(SID, b'x'), (OTHER, b'y')] {
        store
            .create_session(CreateSessionRequest {
                session_id: SessionId::new(sid),
                workspace_id: WorkspaceId::new("ws"),
                title: "private-title".into(),
                baseline_tier: Tier::Low,
                backend_id: "fixture".into(),
                model_id: "fixture".into(),
                features_json: json!(features),
                policy_json: json!({}),
                settings_json: json!({}),
                created_at_ms: 1,
                event_id: EventId::new(format!("create-{sid}")),
                command: None,
            })
            .unwrap();
        let a = store
            .put_attachment(sid, &format!("att_{letter}"), "private.txt", "text/plain", &vec![letter; 40_000], 1)
            .unwrap();
        paths.push(data.join("blobs").join(a.blob.blake3));
    }
    let mut engine = TowerEngine::new(ContextAssemblyConfig::new("private-discipline"));
    for _ in 0..n {
        execute_store_skeletal_handoff(
            &store,
            &SessionId::new(SID),
            &mut engine,
            &features,
            &[],
            HandoffReason::UrgeThreshold,
            0,
        )
        .unwrap();
    }
    alter(&store);
    store.shutdown().unwrap();
    drop(store);
    Snapshot { db: data.join("database.sqlite"), own: paths[0].clone(), other: paths[1].clone(), _dir: dir }
}

fn invoke(db: &Path, sid: &str) -> Value {
    let dir = db.parent().unwrap();
    let before = fs::read(db).unwrap();
    let entries = || {
        let mut list: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        list.sort();
        list
    };
    let names = entries();
    let out = harness_process::command(env!("CARGO_BIN_EXE_harness"))
        .args(["backup", "verify", "--snapshot-db"])
        .arg(db)
        .args(["--session-id", sid])
        .env("HARNESS_HOME", dir.join("absent-private-home"))
        .output()
        .unwrap();
    assert!(out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.success(), result["status"] == "verified", "{result}");
    assert!(!result.to_string().contains("private"));
    assert!(!result.to_string().contains("私有"));
    assert_eq!(before, fs::read(db).unwrap());
    assert_eq!(names, entries(), "must not create WAL, auth, config or a new home");
    result
}
#[test]
fn sealed_snapshot_replays_one_session_without_restore_or_sidecars() {
    let f = snapshot(100, |_| {});
    fs::remove_file(&f.other).unwrap();
    let ok = invoke(&f.db, SID);
    assert_eq!(ok["status"], "verified", "{ok}");
    assert_eq!(ok["checked"]["checkpoints"], 100);
    assert!(ok["checked"]["blobs"].as_u64().unwrap() >= 101);
    assert_eq!(invoke(&f.db, OTHER)["status"], "partial");
    assert_eq!(invoke(&f.db, "private-unknown")["status"], "unreadable");
}
#[test]
fn missing_and_same_size_corrupt_attachments_are_distinct() {
    let f = snapshot(1, |_| {});
    fs::write(&f.own, vec![b'z'; 40_000]).unwrap();
    let corrupt = invoke(&f.db, SID);
    assert_eq!(corrupt["status"], "partial", "{corrupt}");
    assert_eq!(corrupt["checked"]["corrupt"], 1);
    fs::remove_file(&f.own).unwrap();
    let missing = invoke(&f.db, SID);
    assert_eq!(missing["checked"]["missing"], 1, "{missing}");
}
#[test]
fn a_packed_attachment_counts_and_half_of_it_is_corrupt() {
    let f = snapshot(1, |_| {});
    let mut packed = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    packed.write_all(&fs::read(&f.own).unwrap()).unwrap();
    let packed = packed.finish().unwrap();
    fs::write(&f.own, &packed).unwrap();
    let whole = invoke(&f.db, SID);
    assert_eq!(whole["status"], "verified", "{whole}");
    fs::write(&f.own, &packed[..packed.len() / 2]).unwrap();
    let half = invoke(&f.db, SID);
    assert_eq!(half["checked"]["corrupt"], 1, "{half}");
}
#[test]
fn evicted_context_and_divergent_checkpoint_never_certify() {
    let f = snapshot(1, |store| {
        store.write_with(|tx,_|{
            tx.execute("UPDATE blob SET storage='evicted',inline_data=NULL,relpath=NULL WHERE hash IN (SELECT context_spec_hash FROM checkpoint)",[])?;
            Ok(())
        }).unwrap();
    });
    let evicted = invoke(&f.db, SID);
    assert_eq!(evicted["checked"]["evicted"], 1, "{evicted}");
    assert_eq!(evicted["status"], "partial");
    let f = snapshot(2, |store| {
        store
            .write_with(|tx, _| {
                tx.execute("UPDATE checkpoint SET epoch_no=epoch_no+1", [])?;
                Ok(())
            })
            .unwrap();
    });
    let mismatch = invoke(&f.db, SID);
    assert_eq!(mismatch["reason"], "replay_mismatch", "{mismatch}");
}
#[test]
fn unknown_schema_incomplete_and_live_copies_are_not_opened_for_repair() {
    let f = snapshot(0, |_| {});
    assert_eq!(invoke(&f.db, SID)["reason"], "no_checkpoint");
    let f = snapshot(1, |store| {
        store
            .write_with(|tx, _| {
                tx.execute("UPDATE schema_migration SET checksum='private-unknown' WHERE version=1", [])?;
                Ok(())
            })
            .unwrap();
    });
    assert_eq!(invoke(&f.db, SID)["reason"], "unknown_schema");
    fs::write(f.db.with_extension("sqlite-wal"), b"private-uncheckpointed").unwrap();
    assert_eq!(invoke(&f.db, SID)["status"], "unreadable");
    let output = harness_process::command(env!("CARGO_BIN_EXE_harness")).args(["backup", "restore"]).output().unwrap();
    assert!(!output.status.success());
}
#[cfg(unix)]
#[test]
fn symlink_to_even_a_valid_body_cannot_escape_snapshot() {
    let f = snapshot(1, |_| {});
    let outside = f._dir.path().join("private-outside");
    fs::rename(&f.own, &outside).unwrap();
    std::os::unix::fs::symlink(&outside, &f.own).unwrap();
    let result = invoke(&f.db, SID);
    assert_eq!(result["checked"]["unreadable"], 1, "{result}");
    assert_eq!(result["status"], "partial");
}

// Standalone input blocks may survive without an event_blob edge to their
// nested image. Walking only the relational roots would incorrectly pass.
fn message(store: &Store, bytes: Vec<u8>) {
    let recorded = store
        .record_message(harness_store::RecordMessageRequest {
            message_id: harness_types::MessageId::new("private-msg"),
            session_id: SessionId::new(SID),
            run_id: None,
            role: "user".into(),
            body_bytes: bytes,
            media_type: "application/json".into(),
            skeletal_summary: String::new(),
            rationale_text: String::new(),
            is_pinned: false,
            complete: true,
            at_ms: 2,
            event_id: EventId::new("private-event"),
        })
        .unwrap();
    let body = json!({"message_id":"private-msg","role":"user","content_ref":recorded.body_ref,
        "extracted_notes":[],"finish":"stop","complete":true})
    .to_string();
    store
        .write_with(move |tx, _| {
            tx.execute("UPDATE event SET payload_json=?1 WHERE event_id='private-event'", [body])?;
            Ok(())
        })
        .unwrap();
}
#[test]
fn nested_refs_and_malformed_canonical_messages_are_not_silent_fallbacks() {
    let f = snapshot(1, |store| {
        let image = harness_types::BlobRef::from_bytes(b"private-not-in-store", "image/png");
        message(store, serde_json::to_vec(&json!([{"type":"image","blob":image}])).unwrap());
    });
    let result = invoke(&f.db, SID);
    assert_eq!(result["status"], "partial", "{result}");
    assert_eq!(result["checked"]["missing"], 1);
    let f = snapshot(1, |store| message(store, b"not valid JSON".to_vec()));
    assert_eq!(invoke(&f.db, SID)["reason"], "invalid_message");
    let f = snapshot(1, |store| message(store, br#"[{"type":"text","text":"private-message"}]"#.to_vec()));
    assert_eq!(invoke(&f.db, SID)["status"], "verified");
}

#[test]
fn explicit_limits_stream_gaps_and_inline_corruption_fail_closed() {
    for (sql, reason) in [
        ("UPDATE stream SET last_seq=250001 WHERE id='private-session'", "budget"),
        ("UPDATE stream SET last_seq=last_seq+1 WHERE id='private-session'", "event_sequence"),
        ("UPDATE blob SET inline_data=zeroblob(byte_len) WHERE storage='inline'", "blobs"),
    ] {
        let f = snapshot(1, |store| {
            store
                .write_with(move |tx, _| {
                    tx.execute(sql, [])?;
                    Ok(())
                })
                .unwrap()
        });
        let result = invoke(&f.db, SID);
        assert_eq!(result["status"], "partial", "{result}");
        assert_eq!(result["reason"], reason, "{result}");
    }
}

#[test]
fn explicit_home_database_is_never_an_implicit_snapshot() {
    let f = snapshot(1, |_| {});
    let out = harness_process::command(env!("CARGO_BIN_EXE_harness"))
        .env("HARNESS_HOME", f.db.parent().unwrap().parent().unwrap())
        .args(["backup", "verify", "--snapshot-db"])
        .arg(&f.db)
        .args(["--session-id", SID])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let data: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(data["status"], "unreadable");
    assert_eq!(data["checked"]["events"], 0);
}
