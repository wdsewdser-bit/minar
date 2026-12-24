use harness_store::{delete_session_in_tx, Store, StoreConfig, StoreError, INLINE_BLOB_THRESHOLD};
use harness_types::{DeviceScope, WorkspaceId};
use tempfile::TempDir;

#[test]
fn hard_delete_cleans_all_session_tables_and_unreferenced_blobs_preserving_shared() {
    let dir = TempDir::new().unwrap();
    let store = Store::open(StoreConfig::new(dir.path().to_path_buf())).unwrap();
    let dev = harness_types::DeviceId::new("dev-1");
    store
        .register_device(
            dev.clone(),
            "desktop",
            "web",
            "hash-1",
            &[DeviceScope::Read, DeviceScope::Send, DeviceScope::Manage],
            1000,
        )
        .unwrap();
    store.create_workspace(WorkspaceId::new("ws-1"), "/tmp/ws", "/tmp/ws", 1000).unwrap();

    // Put 3 blobs:
    // 1) exclusive inline blob for sess-a
    // 2) exclusive external file blob (>32KB) for sess-a
    // 3) shared external file blob (>32KB) used by BOTH sess-a and sess-b
    let exclusive_inline = store.put_blob(b"exclusive-inline-a", "text/plain").unwrap();
    let exclusive_file_bytes = vec![b'A'; INLINE_BLOB_THRESHOLD + 128];
    let exclusive_file = store.put_blob(&exclusive_file_bytes, "text/plain").unwrap();
    let shared_file_bytes = vec![b'S'; INLINE_BLOB_THRESHOLD + 256];
    let shared_file = store.put_blob(&shared_file_bytes, "text/plain").unwrap();
    // 4) 只被 sess-a 证据句柄引用的外部 blob；5) 两个会话的证据句柄共用；6) sess-a 的证据句柄与 sess-b 的工作集共用
    let evidence_only_bytes = vec![b'E'; INLINE_BLOB_THRESHOLD + 64];
    let evidence_only = store.put_blob(&evidence_only_bytes, "text/plain").unwrap();
    let evidence_shared = store.put_blob(b"evidence-shared-ab", "text/plain").unwrap();
    let workset_shared = store.put_blob(b"workset-shared-ab", "text/plain").unwrap();
    let evidence_only_path = dir.path().join("blobs").join(&evidence_only.blake3);
    assert!(evidence_only_path.exists());
    let (eo_hash, es_hash, ws_hash) =
        (evidence_only.blake3.clone(), evidence_shared.blake3.clone(), workset_shared.blake3.clone());

    let excl_path = dir.path().join("blobs").join(&exclusive_file.blake3);
    let shared_path = dir.path().join("blobs").join(&shared_file.blake3);
    assert!(excl_path.exists());
    assert!(shared_path.exists());

    // Populate sess-a across all session-related tables, and sess-b sharing shared_file.
    let ei_hash = exclusive_inline.blake3.clone();
    let ef_hash = exclusive_file.blake3.clone();
    let sf_hash = shared_file.blake3.clone();
    store
        .write_with(move |tx, _| {
            tx.execute("INSERT INTO stream(id,kind,last_seq) VALUES ('sess-a','session',3)", [])?;
            tx.execute("INSERT INTO stream(id,kind,last_seq) VALUES ('sess-b','session',1)", [])?;
            tx.execute(
                "INSERT INTO session(id,workspace_id,title,baseline_tier,active_tier,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
                 VALUES ('sess-a','ws-1','Session A','med','med','mock','m','{}','{}','{}','idle',1000,1000)",
                [],
            )?;
            tx.execute(
                "INSERT INTO session(id,workspace_id,title,baseline_tier,active_tier,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
                 VALUES ('sess-b','ws-1','Session B','med','med','mock','m','{}','{}','{}','idle',1001,1001)",
                [],
            )?;
            // Events on sess-a, sess-b, and global session.listed
            tx.execute(
                "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json)
                 VALUES ('ev-a1','sess-a',1,'session.created',1,1000,NULL,'{}')",
                [],
            )?;
            tx.execute(
                "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json)
                 VALUES ('ev-a2','sess-a',2,'input.enqueued',1,1010,'run-a1','{}')",
                [],
            )?;
            tx.execute(
                "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json)
                 VALUES ('ev-a3','sess-a',3,'message.finalized',1,1020,'run-a1','{}')",
                [],
            )?;
            let gseq_a2: i64 = tx.query_row("SELECT gseq FROM event WHERE event_id='ev-a2'", [], |r| r.get(0))?;
            let gseq_a3: i64 = tx.query_row("SELECT gseq FROM event WHERE event_id='ev-a3'", [], |r| r.get(0))?;
            tx.execute(
                "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
                 VALUES ('ev-b1','sess-b',1,'session.created',1,1001,'{}')",
                [],
            )?;
            tx.execute("UPDATE stream SET last_seq = 2 WHERE id = 'global'", [])?;
            tx.execute(
                "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
                 VALUES ('ev-g1','global',1,'session.listed',1,1000,'{\"session_id\":\"sess-a\",\"title\":\"Session A\"}')",
                [],
            )?;
            tx.execute(
                "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
                 VALUES ('ev-g2','global',2,'session.listed',1,1001,'{\"session_id\":\"sess-b\",\"title\":\"Session B\"}')",
                [],
            )?;

            tx.execute(
                "INSERT INTO event_blob(event_id,blob_hash,purpose) VALUES ('ev-a1',?1,'extra')",
                [&ei_hash],
            )?;
            tx.execute(
                "INSERT INTO artifact(id,version,session_id,kind,body_hash,source_event_id,created_at_ms)
                 VALUES ('art-a',1,'sess-a','summary',?1,'ev-a1',1000)",
                [&ef_hash],
            )?;
            tx.execute(
                "INSERT INTO message(id,session_id,run_id,role,finalized_seq,body_hash,canonical_bytes_hash,skeletal_summary,complete,source_event_id)
                 VALUES ('msg-a1','sess-a','run-a1','user',3,?1,?2,'hi',1,'ev-a3')",
                (&ei_hash, &sf_hash),
            )?;
            // Older versions filled the search table by trigger; its rows hold message text.
            tx.execute(
                "INSERT INTO message_search(message_id,session_id,seq,skeletal_text) VALUES ('msg-a1','sess-a',3,'hi')",
                [],
            )?;
            tx.execute(
                "INSERT INTO message_alias(duplicate_id,canonical_id,session_id) VALUES ('dup-a','msg-a1','sess-a')",
                [],
            )?;
            tx.execute(
                "INSERT INTO message(id,session_id,run_id,role,finalized_seq,body_hash,canonical_bytes_hash,skeletal_summary,complete,source_event_id)
                 VALUES ('msg-b1','sess-b',NULL,'user',1,?1,NULL,'keep',1,'ev-b1')",
                [&sf_hash],
            )?;
            tx.execute(
                "INSERT INTO checkpoint(id,session_id,through_seq,through_gseq,epoch_no,basis_checkpoint_id,context_spec_hash,context_hash,file_change_cut,created_at_ms)
                 VALUES ('cp-a1','sess-a',3,?1,1,NULL,?2,'ctxh',0,1020)",
                (gseq_a3, &ef_hash),
            )?;
            tx.execute(
                "INSERT INTO checkpoint(id,session_id,through_seq,through_gseq,epoch_no,basis_checkpoint_id,context_spec_hash,context_hash,file_change_cut,created_at_ms)
                 VALUES ('cp-a2','sess-a',3,?1,1,'cp-a1',?2,'ctxh2',0,1021)",
                (gseq_a3, &ef_hash),
            )?;
            tx.execute(
                "UPDATE session SET active_checkpoint_id='cp-a2', tx_start_checkpoint_id='cp-a1' WHERE id='sess-a'",
                [],
            )?;
            tx.execute(
                "INSERT INTO checkpoint_message(checkpoint_id,ordinal,message_id) VALUES ('cp-a1',0,'msg-a1')",
                [],
            )?;
            tx.execute(
                "INSERT INTO checkpoint_blob(checkpoint_id,blob_hash) VALUES ('cp-a1',?1)",
                [&ef_hash],
            )?;
            tx.execute(
                "INSERT INTO backend_checkpoint(checkpoint_id,backend_id,scope_hash,native_session_id,native_boundary_id,binding_hash,executable_version,adapter_version)
                 VALUES ('cp-a1','mock','sh','ns','nb',?1,'1','1')",
                [&ei_hash],
            )?;
            tx.execute(
                "INSERT INTO ledger_note(id,session_id,kind,status,content,is_pinned,source_event_id,created_at_ms,updated_at_ms)
                 VALUES ('note-a1','sess-a','decision','active','keep this',1,'ev-a1',1000,1000)",
                [],
            )?;
            tx.execute(
                "INSERT INTO chapter_card(id,session_id,start_seq,end_seq,title,user_quotes_json,outcome_summary,token_count,source_event_id,created_at_ms)
                 VALUES ('card-a1','sess-a',1,3,'ch1','[]','done',10,'ev-a3',1020)",
                [],
            )?;
            tx.execute(
                "INSERT INTO file_workset(workspace_id,session_id,path_key,path_display,current_blob_hash,rev_short,last_touched_seq,updated_at_ms)
                 VALUES ('ws-1','sess-a','a.txt','a.txt',?1,'12345678',3,1020)",
                [&ef_hash],
            )?;
            tx.execute(
                "INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms,ended_at_ms)
                 VALUES ('run-a1','sess-a',1,'med','mock','m','medium','succeeded','{}','{}',1005,1020)",
                [],
            )?;
            tx.execute(
                "INSERT INTO inbox(id,session_id,enqueued_seq,content_hash,device_id,requested_delivery,state,delivered_run_id,created_at_ms)
                 VALUES ('inb-a1','sess-a',2,?1,'dev-1','queue','delivered','run-a1',1010)",
                [&ei_hash],
            )?;
            tx.execute(
                "INSERT INTO tool_call(id,run_id,name,version,state,effect_class,args_hash,result_hash)
                 VALUES ('tc-a1','run-a1','exec','1','completed','mutate',?1,?2)",
                (&ei_hash, &ef_hash),
            )?;
            tx.execute(
                "INSERT INTO job(id,session_id,parent_run_id,call_id,kind,state,spec_json,created_at_ms,updated_at_ms)
                 VALUES ('job-a1','sess-a','run-a1','tc-a1','exec','succeeded','{}',1010,1020)",
                [],
            )?;
            tx.execute(
                "INSERT INTO permission(id,session_id,call_id,request_json,state,expires_at_ms)
                 VALUES ('perm-a1','sess-a','tc-a1','{}','resolved',9999)",
                [],
            )?;
            tx.execute(
                "INSERT INTO file_change(id,workspace_id,call_id,source_checkpoint_id,path_display,path_key,operation,before_exists,before_blob_hash,before_blake3,after_exists,after_blob_hash,after_blake3,metadata_json,phase,prepared_gseq,completed_gseq)
                 VALUES ('fc-a1','ws-1','tc-a1','cp-a1','a.txt','a.txt','replace',1,?1,?1,1,?2,?2,'{}','applied',?3,?4)",
                (&ei_hash, &ef_hash, gseq_a2, gseq_a3),
            )?;
            tx.execute(
                "INSERT INTO usage(id,run_id,request_key,quota_bucket_id,source,native_json,cost_policy_json,finalized_at_ms)
                 VALUES ('usg-a1','run-a1','rk1','qb1','reported','{}','{}',1020)",
                [],
            )?;
            tx.execute(
                "INSERT INTO config_entry(scope,owner_id,revision,body_json,source_event_id)
                 VALUES ('session','sess-a',1,'{}','ev-a1')",
                [],
            )?;
            tx.execute(
                "INSERT INTO projection_checkpoint(stream_id,through_seq,reducer_version,state_hash)
                 VALUES ('sess-a',3,1,?1)",
                [&ei_hash],
            )?;
            for (handle, session, hash) in [("evh-a1", "sess-a", &eo_hash), ("evh-a2", "sess-a", &es_hash), ("evh-a3", "sess-a", &ws_hash), ("evh-b1", "sess-b", &es_hash)] {
                tx.execute(
                    "INSERT INTO evidence_handle(handle,session_id,blob_hash,captured_bytes,created_at_ms) VALUES (?1,?2,?3,1,1000)",
                    (handle, session, hash),
                )?;
            }
            tx.execute(
                "INSERT INTO evidence_read_log(session_id,handle,caller,anchor,slice_start,slice_end,bytes_read,created_at_ms)
                 VALUES ('sess-a','evh-a1','main','head',0,1,1,1000)",
                [],
            )?;
            tx.execute(
                "INSERT INTO file_workset(workspace_id,session_id,path_key,path_display,current_blob_hash,rev_short,last_touched_seq,updated_at_ms)
                 VALUES ('ws-1','sess-b','shared.rs','shared.rs',?1,'abcd1234',1,1001)",
                [&ws_hash],
            )?;
            Ok(())
        })
        .unwrap();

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
    let ei_h = exclusive_inline.blake3;
    let ef_h = exclusive_file.blake3;
    let sf_h = shared_file.blake3;
    store
        .read_with(|c| {
            let checks = [
                ("session", "SELECT COUNT(*) FROM session WHERE id='sess-a'"),
                ("stream", "SELECT COUNT(*) FROM stream WHERE id='sess-a'"),
                ("event", "SELECT COUNT(*) FROM event WHERE stream_id='sess-a'"),
                ("global session.listed", "SELECT COUNT(*) FROM event WHERE stream_id='global' AND type='session.listed' AND json_extract(payload_json,'$.session_id')='sess-a'"),
                ("event_blob", "SELECT COUNT(*) FROM event_blob WHERE event_id LIKE 'ev-a%'"),
                ("artifact", "SELECT COUNT(*) FROM artifact WHERE session_id='sess-a'"),
                ("message", "SELECT COUNT(*) FROM message WHERE session_id='sess-a'"),
                ("message_alias", "SELECT COUNT(*) FROM message_alias WHERE session_id='sess-a'"),
                ("message_search", "SELECT COUNT(*) FROM message_search WHERE session_id='sess-a'"),
                ("checkpoint", "SELECT COUNT(*) FROM checkpoint WHERE session_id='sess-a'"),
                ("checkpoint_message", "SELECT COUNT(*) FROM checkpoint_message WHERE checkpoint_id LIKE 'cp-a%'"),
                ("checkpoint_blob", "SELECT COUNT(*) FROM checkpoint_blob WHERE checkpoint_id LIKE 'cp-a%'"),
                ("backend_checkpoint", "SELECT COUNT(*) FROM backend_checkpoint WHERE checkpoint_id LIKE 'cp-a%'"),
                ("ledger_note", "SELECT COUNT(*) FROM ledger_note WHERE session_id='sess-a'"),
                ("chapter_card", "SELECT COUNT(*) FROM chapter_card WHERE session_id='sess-a'"),
                ("file_workset", "SELECT COUNT(*) FROM file_workset WHERE session_id='sess-a'"),
                ("run", "SELECT COUNT(*) FROM run WHERE session_id='sess-a'"),
                ("inbox", "SELECT COUNT(*) FROM inbox WHERE session_id='sess-a'"),
                ("tool_call", "SELECT COUNT(*) FROM tool_call WHERE id='tc-a1'"),
                ("job", "SELECT COUNT(*) FROM job WHERE session_id='sess-a'"),
                ("permission", "SELECT COUNT(*) FROM permission WHERE session_id='sess-a'"),
                ("file_change", "SELECT COUNT(*) FROM file_change WHERE id='fc-a1'"),
                ("usage", "SELECT COUNT(*) FROM usage WHERE id='usg-a1'"),
                ("config_entry", "SELECT COUNT(*) FROM config_entry WHERE owner_id='sess-a'"),
                ("projection_checkpoint", "SELECT COUNT(*) FROM projection_checkpoint WHERE stream_id='sess-a'"),
                ("evidence_handle", "SELECT COUNT(*) FROM evidence_handle WHERE session_id='sess-a'"),
                ("evidence_read_log", "SELECT COUNT(*) FROM evidence_read_log WHERE session_id='sess-a'"),
            ];
            for (name, sql) in checks {
                let cnt: i64 = c.query_row(sql, [], |r| r.get(0))?;
                assert_eq!(cnt, 0, "orphan rows remained in {name}");
            }
            let excl_blobs: i64 = c.query_row(
                "SELECT COUNT(*) FROM blob WHERE hash IN (?1, ?2)",
                (&ei_h, &ef_h),
                |r| r.get(0),
            )?;
            assert_eq!(excl_blobs, 0);
            let shared_blobs: i64 = c.query_row(
                "SELECT COUNT(*) FROM blob WHERE hash = ?1",
                [&sf_h],
                |r| r.get(0),
            )?;
            assert_eq!(shared_blobs, 1, "shared blob row must survive");
            // 另一个会话的证据句柄或工作集仍引用的 blob 不能被删 / Blobs still referenced by another session's evidence handle or workset must survive.
            let still_referenced: i64 = c.query_row(
                "SELECT COUNT(*) FROM blob WHERE hash IN (?1, ?2)",
                (&evidence_shared.blake3, &workset_shared.blake3),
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
