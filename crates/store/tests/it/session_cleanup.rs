use crate::support::insert_device;
use harness_store::{delete_session_in_tx, Store, StoreConfig, StoreError, INLINE_BLOB_THRESHOLD};
use harness_types::{BlobRef, WorkspaceId};
use tempfile::TempDir;

/// The bodies that the rows of the two sessions refer to.
struct Bodies {
    exclusive_inline: BlobRef,
    exclusive_file: BlobRef,
    shared_file: BlobRef,
    evidence_only: BlobRef,
    evidence_shared: BlobRef,
    workset_shared: BlobRef,
}

/// Session sess-a with rows in every table, and sess-b, which shares three of its bodies.
fn fill_two_sessions(store: &Store) -> Bodies {
    let file =
        |byte: u8, extra: usize| store.put_blob(&vec![byte; INLINE_BLOB_THRESHOLD + extra], "text/plain").unwrap();
    let bodies = Bodies {
        exclusive_inline: store.put_blob(b"exclusive-inline-a", "text/plain").unwrap(),
        exclusive_file: file(b'A', 128),
        // A message of sess-b refers to it too.
        shared_file: file(b'S', 256),
        // Only an evidence handle of sess-a refers to it.
        evidence_only: file(b'E', 64),
        // Evidence handles of both sessions refer to it.
        evidence_shared: store.put_blob(b"evidence-shared-ab", "text/plain").unwrap(),
        // An evidence handle of sess-a and the workset of sess-b refer to it.
        workset_shared: store.put_blob(b"workset-shared-ab", "text/plain").unwrap(),
    };
    let rows = format!(
        r#"
            INSERT INTO stream(id,kind,last_seq) VALUES ('sess-a','session',3);
            INSERT INTO stream(id,kind,last_seq) VALUES ('sess-b','session',1);
            INSERT INTO session(id,workspace_id,title,baseline_tier,active_tier,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
                VALUES ('sess-a','ws-1','Session A','med','med','mock','m','{{}}','{{}}','{{}}','idle',1000,1000);
            INSERT INTO session(id,workspace_id,title,baseline_tier,active_tier,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
                VALUES ('sess-b','ws-1','Session B','med','med','mock','m','{{}}','{{}}','{{}}','idle',1001,1001);
            -- Events on sess-a, sess-b, and global session.listed
            INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json)
                VALUES ('ev-a1','sess-a',1,'session.created',1,1000,NULL,'{{}}');
            INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json)
                VALUES ('ev-a2','sess-a',2,'input.enqueued',1,1010,'run-a1','{{}}');
            INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json)
                VALUES ('ev-a3','sess-a',3,'message.finalized',1,1020,'run-a1','{{}}');
            INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
                VALUES ('ev-b1','sess-b',1,'session.created',1,1001,'{{}}');
            UPDATE stream SET last_seq = 2 WHERE id = 'global';
            INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
                VALUES ('ev-g1','global',1,'session.listed',1,1000,'{{"session_id":"sess-a","title":"Session A"}}');
            INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
                VALUES ('ev-g2','global',2,'session.listed',1,1001,'{{"session_id":"sess-b","title":"Session B"}}');
            INSERT INTO event_blob(event_id,blob_hash,purpose) VALUES ('ev-a1','{inline}','extra');
            INSERT INTO message(id,session_id,run_id,role,finalized_seq,body_hash,canonical_bytes_hash,skeletal_summary,complete,source_event_id)
                VALUES ('msg-a1','sess-a','run-a1','user',3,'{inline}','{shared}','hi',1,'ev-a3');
            -- Older versions filled the search table by trigger; its rows hold message text.
            INSERT INTO message_search(message_id,session_id,seq,skeletal_text) VALUES ('msg-a1','sess-a',3,'hi');
            INSERT INTO message_alias(duplicate_id,canonical_id,session_id) VALUES ('dup-a','msg-a1','sess-a');
            INSERT INTO message(id,session_id,run_id,role,finalized_seq,body_hash,canonical_bytes_hash,skeletal_summary,complete,source_event_id)
                VALUES ('msg-b1','sess-b',NULL,'user',1,'{shared}',NULL,'keep',1,'ev-b1');
            INSERT INTO checkpoint(id,session_id,through_seq,through_gseq,epoch_no,basis_checkpoint_id,context_spec_hash,context_hash,file_change_cut,created_at_ms)
                VALUES ('cp-a1','sess-a',3,(SELECT gseq FROM event WHERE event_id='ev-a3'),1,NULL,'{file}','ctxh',0,1020);
            INSERT INTO checkpoint(id,session_id,through_seq,through_gseq,epoch_no,basis_checkpoint_id,context_spec_hash,context_hash,file_change_cut,created_at_ms)
                VALUES ('cp-a2','sess-a',3,(SELECT gseq FROM event WHERE event_id='ev-a3'),1,'cp-a1','{file}','ctxh2',0,1021);
            UPDATE session SET active_checkpoint_id='cp-a2', tx_start_checkpoint_id='cp-a1' WHERE id='sess-a';
            INSERT INTO checkpoint_blob(checkpoint_id,blob_hash) VALUES ('cp-a1','{file}');
            INSERT INTO ledger_note(id,session_id,kind,status,content,is_pinned,source_event_id,created_at_ms,updated_at_ms)
                VALUES ('note-a1','sess-a','decision','active','keep this',1,'ev-a1',1000,1000);
            INSERT INTO chapter_card(id,session_id,start_seq,end_seq,title,user_quotes_json,outcome_summary,token_count,source_event_id,created_at_ms)
                VALUES ('card-a1','sess-a',1,3,'ch1','[]','done',10,'ev-a3',1020);
            INSERT INTO file_workset(workspace_id,session_id,path_key,path_display,current_blob_hash,rev_short,last_touched_seq,updated_at_ms)
                VALUES ('ws-1','sess-a','a.txt','a.txt','{file}','12345678',3,1020);
            INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms,ended_at_ms)
                VALUES ('run-a1','sess-a',1,'med','mock','m','medium','succeeded','{{}}','{{}}',1005,1020);
            INSERT INTO job(id,session_id,parent_run_id,kind,state,spec_json,created_at_ms,updated_at_ms)
                VALUES ('job-a1','sess-a','run-a1','exec','succeeded','{{}}',1010,1020);
            INSERT INTO file_change(id,workspace_id,source_checkpoint_id,path_display,path_key,operation,before_exists,before_blob_hash,before_blake3,after_exists,after_blob_hash,after_blake3,metadata_json,phase,prepared_gseq,completed_gseq)
                VALUES ('fc-a1','ws-1','cp-a1','a.txt','a.txt','replace',1,'{inline}','{inline}',1,'{file}','{file}','{{}}','applied',(SELECT gseq FROM event WHERE event_id='ev-a2'),(SELECT gseq FROM event WHERE event_id='ev-a3'));
            INSERT INTO usage(id,run_id,request_key,quota_bucket_id,source,native_json,cost_policy_json,finalized_at_ms)
                VALUES ('usg-a1','run-a1','rk1','qb1','reported','{{}}','{{}}',1020);
            INSERT INTO config_entry(scope,owner_id,revision,body_json,source_event_id)
                VALUES ('session','sess-a',1,'{{}}','ev-a1');
            INSERT INTO evidence_handle(handle,session_id,blob_hash,captured_bytes,created_at_ms)
                VALUES ('evh-a1','sess-a','{evidence_only}',1,1000),('evh-a2','sess-a','{evidence_shared}',1,1000),('evh-a3','sess-a','{workset_shared}',1,1000),('evh-b1','sess-b','{evidence_shared}',1,1000);
            INSERT INTO evidence_read_log(session_id,handle,caller,anchor,slice_start,slice_end,bytes_read,created_at_ms)
                VALUES ('sess-a','evh-a1','main','head',0,1,1,1000);
            INSERT INTO file_workset(workspace_id,session_id,path_key,path_display,current_blob_hash,rev_short,last_touched_seq,updated_at_ms)
                VALUES ('ws-1','sess-b','shared.rs','shared.rs','{workset_shared}','abcd1234',1,1001);
        "#,
        inline = bodies.exclusive_inline.blake3,
        file = bodies.exclusive_file.blake3,
        shared = bodies.shared_file.blake3,
        evidence_only = bodies.evidence_only.blake3,
        evidence_shared = bodies.evidence_shared.blake3,
        workset_shared = bodies.workset_shared.blake3,
    );
    store.write_with(move |tx, _| Ok(tx.execute_batch(&rows)?)).unwrap();
    bodies
}

#[test]
fn hard_delete_cleans_all_session_tables_and_unreferenced_blobs_preserving_shared() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(StoreConfig::new(dir.path().to_path_buf())).unwrap();
    insert_device(&store, "dev-1");
    store.create_workspace(WorkspaceId::new("ws-1"), "/tmp/ws", "/tmp/ws", 1000).unwrap();

    let bodies = fill_two_sessions(&store);
    let path = |body: &BlobRef| dir.path().join("blobs").join(&body.blake3);
    let evidence_only_path = path(&bodies.evidence_only);
    let excl_path = path(&bodies.exclusive_file);
    let shared_path = path(&bodies.shared_file);
    assert!(evidence_only_path.exists());
    assert!(excl_path.exists());
    assert!(shared_path.exists());

    // Revision conflict leaves everything untouched.
    let err = store.write_with(|tx, root| delete_session_in_tx(tx, root, "sess-a", Some(2))).unwrap_err();
    assert!(matches!(err, StoreError::RevisionConflict { .. }));

    // Delete with matching seq=3 succeeds.
    let res = store.write_with(|tx, root| delete_session_in_tx(tx, root, "sess-a", Some(3))).unwrap();
    assert_eq!(res.prior_seq, 3);
    assert_eq!(res.deleted_blobs, 3); // exclusive_inline + exclusive_file + evidence_only
    store.cleanup_deleted_session_files(res.files_to_delete);
    assert!(
        !evidence_only_path.exists(),
        "blob referenced only by the deleted session's evidence handle must be deleted"
    );

    assert!(!excl_path.exists(), "exclusive external blob file must be deleted");
    assert!(shared_path.exists(), "shared external blob file must be preserved");

    // Verify ZERO orphan rows remain for sess-a across every table.
    store
        .read_with(|c| {
            let checks = [
                ("session", "SELECT COUNT(*) FROM session WHERE id='sess-a'"),
                ("stream", "SELECT COUNT(*) FROM stream WHERE id='sess-a'"),
                ("event", "SELECT COUNT(*) FROM event WHERE stream_id='sess-a'"),
                ("global session.listed", "SELECT COUNT(*) FROM event WHERE stream_id='global' AND type='session.listed' AND json_extract(payload_json,'$.session_id')='sess-a'"),
                ("event_blob", "SELECT COUNT(*) FROM event_blob WHERE event_id LIKE 'ev-a%'"),
                ("message", "SELECT COUNT(*) FROM message WHERE session_id='sess-a'"),
                ("message_alias", "SELECT COUNT(*) FROM message_alias WHERE session_id='sess-a'"),
                ("message_search", "SELECT COUNT(*) FROM message_search WHERE session_id='sess-a'"),
                ("checkpoint", "SELECT COUNT(*) FROM checkpoint WHERE session_id='sess-a'"),
                ("checkpoint_blob", "SELECT COUNT(*) FROM checkpoint_blob WHERE checkpoint_id LIKE 'cp-a%'"),
                ("ledger_note", "SELECT COUNT(*) FROM ledger_note WHERE session_id='sess-a'"),
                ("chapter_card", "SELECT COUNT(*) FROM chapter_card WHERE session_id='sess-a'"),
                ("file_workset", "SELECT COUNT(*) FROM file_workset WHERE session_id='sess-a'"),
                ("run", "SELECT COUNT(*) FROM run WHERE session_id='sess-a'"),
                ("job", "SELECT COUNT(*) FROM job WHERE session_id='sess-a'"),
                ("file_change", "SELECT COUNT(*) FROM file_change WHERE id='fc-a1'"),
                ("usage", "SELECT COUNT(*) FROM usage WHERE id='usg-a1'"),
                ("config_entry", "SELECT COUNT(*) FROM config_entry WHERE owner_id='sess-a'"),
                ("evidence_handle", "SELECT COUNT(*) FROM evidence_handle WHERE session_id='sess-a'"),
                ("evidence_read_log", "SELECT COUNT(*) FROM evidence_read_log WHERE session_id='sess-a'"),
            ];
            for (name, sql) in checks {
                let cnt: i64 = c.query_row(sql, [], |r| r.get(0))?;
                assert_eq!(cnt, 0, "orphan rows remained in {name}");
            }
            let excl_blobs: i64 = c.query_row(
                "SELECT COUNT(*) FROM blob WHERE hash IN (?1, ?2)",
                (&bodies.exclusive_inline.blake3, &bodies.exclusive_file.blake3),
                |r| r.get(0),
            )?;
            assert_eq!(excl_blobs, 0);
            let shared_blobs: i64 = c.query_row(
                "SELECT COUNT(*) FROM blob WHERE hash = ?1",
                [&bodies.shared_file.blake3],
                |r| r.get(0),
            )?;
            assert_eq!(shared_blobs, 1, "shared blob row must survive");
            // Blobs that the evidence or the workset of another session still refers to must survive.
            let still_referenced: i64 = c.query_row(
                "SELECT COUNT(*) FROM blob WHERE hash IN (?1, ?2)",
                (&bodies.evidence_shared.blake3, &bodies.workset_shared.blake3),
                |r| r.get(0),
            )?;
            assert_eq!(still_referenced, 2);
            let b_handles: i64 = c.query_row("SELECT COUNT(*) FROM evidence_handle WHERE session_id='sess-b'", [], |r| r.get(0))?;
            assert_eq!(b_handles, 1);
            let b_sessions: i64 = c.query_row("SELECT COUNT(*) FROM session WHERE id='sess-b'", [], |r| r.get(0))?;
            assert_eq!(b_sessions, 1, "other session must remain intact");
            Ok(())
        })
        .unwrap();

    store.shutdown().unwrap();
}

#[test]
fn cannot_delete_session_with_active_run() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(StoreConfig::new(dir.path().to_path_buf())).unwrap();
    store.create_workspace(WorkspaceId::new("ws-1"), "/tmp/ws2", "/tmp/ws2", 1000).unwrap();
    store
        .write_with(|tx, _| {
            tx.execute("INSERT INTO stream(id,kind,last_seq) VALUES ('sess-run','session',1)", [])?;
            tx.execute(
                "INSERT INTO session(id,workspace_id,title,baseline_tier,active_tier,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
                 VALUES ('sess-run','ws-1','Running','med','med','mock','m','{}','{}','{}','running',1000,1000)",
                [],
            )?;
            tx.execute(
                "INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms)
                 VALUES ('run-1','sess-run',1,'med','mock','m','medium','running','{}','{}',1000)",
                [],
            )?;
            Ok(())
        })
        .unwrap();

    let err = store.write_with(|tx, root| delete_session_in_tx(tx, root, "sess-run", Some(1))).unwrap_err();
    assert!(matches!(err, StoreError::SessionBusy { .. }));

    // Also verify if state='idle' in session table, an active row in run table STILL blocks deletion.
    store
        .write_with(|tx, _| {
            tx.execute("UPDATE session SET state='idle' WHERE id='sess-run'", [])?;
            Ok(())
        })
        .unwrap();
    let err2 = store.write_with(|tx, root| delete_session_in_tx(tx, root, "sess-run", Some(1))).unwrap_err();
    assert!(matches!(err2, StoreError::SessionBusy { .. }));

    store.shutdown().unwrap();
}

/// Every per-session row that carries text or state of the session, under the key its writer uses.
#[test]
fn deleting_a_session_removes_all_of_its_meta_rows_and_permission_rules() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(StoreConfig::new(dir.path())).unwrap();
    store.create_workspace(WorkspaceId::new("w"), "w", "w", 0).unwrap();
    let left: Vec<String> = store
        .write_with(|tx, root| {
            for sid in ["gone", "kept"] {
                tx.execute("INSERT INTO stream(id,kind,last_seq) VALUES (?1,'session',0)", [sid])?;
                tx.execute(
                    "INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
                     VALUES (?1,'w','A','mock','m','{}','{}','{}','idle',0,0)",
                    [sid],
                )?;
                tx.execute(
                    "INSERT INTO job(id,session_id,kind,state,spec_json,created_at_ms,updated_at_ms) VALUES ('job-'||?1,?1,'subagent','succeeded','{}',0,0)",
                    [sid],
                )?;
                tx.execute(
                    "INSERT INTO permission_always_rule(session_id,action,directory,command_prefix,created_at_ms) VALUES (?1,'bash','w','cargo',0)",
                    [sid],
                )?;
                for key in [
                    "agy_route",
                    "auto_selection",
                    "claude_native_model",
                    "claude_window",
                    "context_ack:agy",
                    "context_ack:claude-bridge",
                    "evidence_read_meter",
                    "ledger_nudge",
                    "persistent_quota_rejection",
                    "provider_resume:claude",
                    "subagent_done_when",
                    "subagent_paused",
                ] {
                    tx.execute("INSERT INTO meta(key,value_json) VALUES (?1||':'||?2,'{}')", [key, sid])?;
                }
                tx.execute("INSERT INTO meta(key,value_json) VALUES ('team_exact_check:job-'||?1,'{}')", [sid])?;
            }
            delete_session_in_tx(tx, root, "gone", Some(0))?;
            let mut rows = tx.prepare(
                "SELECT key FROM meta WHERE key GLOB '*gone*' UNION ALL SELECT command_prefix FROM permission_always_rule WHERE session_id='gone'",
            )?;
            let left = rows.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
            let kept: i64 = tx.query_row(
                "SELECT (SELECT COUNT(*) FROM meta WHERE key GLOB '*kept') + (SELECT COUNT(*) FROM permission_always_rule)",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(kept, 14, "rows of another session must stay");
            Ok(left)
        })
        .unwrap();
    assert!(left.is_empty(), "left behind: {left:?}");
}

#[test]
fn hard_delete_removes_only_owned_cache_records_and_backend_anchors() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(StoreConfig::new(dir.path())).unwrap();
    store.create_workspace(WorkspaceId::new("w"), "w", "w", 0).unwrap();
    store.write_with(|tx, root| {
        tx.execute("INSERT INTO stream(id,kind,last_seq) VALUES ('s_a','session',1)", [])?;
        tx.execute("INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
            VALUES ('s_a','w','A','mock','m','{}','{}','{}','idle',0,0)", [])?;
        tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json)
            VALUES ('e','s_a',1,'run.finished',1,0,'r','{}')", [])?;
        for sid in ["s_a", "sxa", "s_a:child"] {
            for key in [format!("backend_anchor:{sid}:r"), format!("cache_activity:{sid}"),
                format!("cache_keepalive_baseline_v1:{sid}"), format!("provider_resume:claude-bridge:{sid}")] {
                tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,'{}')", [key])?;
            }
        }
        let _ = delete_session_in_tx(tx, root, "s_a", Some(1))?;
        for sid in ["s_a", "sxa", "s_a:child"] {
            let n: i64 = tx.query_row("SELECT COUNT(*) FROM meta WHERE key IN ('backend_anchor:'||?1||':r',
                'cache_activity:'||?1,'cache_keepalive_baseline_v1:'||?1,'provider_resume:claude-bridge:'||?1)", [sid], |r|r.get(0))?;
            assert_eq!(n, if sid == "s_a" { 0 } else { 4 });
        }
        Ok(())
    }).unwrap();
}
