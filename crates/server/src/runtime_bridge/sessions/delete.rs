//! Archiving and deleting a session.

use super::*;

impl RuntimeService {
    pub async fn session_archive(&self, device: &Device, params: Value) -> Result<Value> {
        let session_id = params.get("session_id").and_then(Value::as_str).ok_or_else(Error::invalid)?;
        let expected_seq = params.get("expected_seq").and_then(Value::as_str).ok_or_else(Error::invalid)?;
        let archived = params.get("archived").and_then(Value::as_bool).ok_or_else(Error::invalid)?;
        let command = params.get("command").cloned().ok_or_else(Error::invalid)?;
        self.session_update(
            device,
            json!({
                "command": command,
                "session_id": session_id,
                "expected_seq": expected_seq,
                "patch": { "archived": archived }
            }),
        )
        .await
    }

    pub async fn session_delete(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let cmd = parse_idempotent_command(device, "session.delete", &params)?;
        let session_id = params
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && *s != "global")
            .ok_or_else(Error::invalid)?
            .to_owned();
        let expected_seq =
            params.get("expected_seq").map(|v| v.as_str().ok_or_else(Error::invalid).and_then(decimal)).transpose()?;

        let hold = self.bring_to_rest(&session_id, expected_seq).await;
        // A repeated request finds the session gone, and gets the answer of the first one.
        if let Some(replayed) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(replayed);
        }
        let hold = hold?;
        let sid = session_id.clone();
        let cmd_clone = cmd.clone();
        let now = auth::now_ms();
        let evt_id = format!("evt_{}", auth::random_secret()?);
        let expected_seq = hold.expected_seq;
        let (out, files_to_delete, deleted_children) = self.dispatcher.commit(move |store| {
            store
                .write_with(move |tx, root_dir| {
                    if let Some(prev) = query_dedupe_in_tx(tx, &cmd_clone)? {
                        return Ok((prev, Default::default(), Vec::new()));
                    }
                    let del = harness_store::delete_session_in_tx(tx, root_dir, &sid, expected_seq)?;
                    tx.execute("UPDATE stream SET last_seq = last_seq + 1 WHERE id = 'global'", [])?;
                    let g_seq: i64 =
                        tx.query_row("SELECT last_seq FROM stream WHERE id = 'global'", [], |r| r.get(0))?;
                    let payload = json!({ "session_id": sid }).to_string();
                    tx.execute(
                        "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
                         VALUES (?1,'global',?2,'session.deleted',1,?3,?4)",
                        (&evt_id, g_seq, now, &payload),
                    )?;
                    let gseq = tx.last_insert_rowid() as u64;
                    let acceptance = json!({
                        "session_id": sid,
                        "deleted": true,
                        "seq": del.prior_seq.to_string(),
                        "deleted_blobs": del.deleted_blobs,
                    });
                    let acceptance_str = serde_json::to_string(&acceptance)?;
                    insert_dedupe_in_tx(tx, &cmd_clone, gseq, &acceptance_str)?;
                    Ok((acceptance, del.files_to_delete, del.deleted_children))
                })
                .map_err(Error::from)
        })?;

        self.forget_session_runtime(&session_id).await;
        for child in deleted_children {
            self.forget_session_runtime(&child).await;
        }
        self.store.cleanup_deleted_session_files(files_to_delete);

        Ok(out)
    }
}

pub(in crate::runtime_bridge) fn is_archived(store: &Store, sid: &str) -> Result<bool> {
    let sid = sid.to_owned();
    Ok(store.read_with(move |c| {
        Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM session WHERE id=?1 AND state='archived')", [&sid], |r| {
            r.get::<_, bool>(0)
        })?)
    })?)
}
