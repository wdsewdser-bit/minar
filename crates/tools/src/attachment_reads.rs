//! Only the attached session's claimed, exact upload paths may bypass the workspace read boundary.
use crate::{
    files::{read_file_with_cancel, ReadOptions, ReadResult},
    CancelToken, ToolsError,
};
use harness_store::Store;
use std::path::{Path, PathBuf};

pub(crate) fn read_attachment(
    store: &Store,
    session: Option<&str>,
    path: &str,
    opts: ReadOptions,
    cancel: Option<&CancelToken>,
) -> Option<Result<ReadResult, ToolsError>> {
    let file = claimed_path(store, session?, Path::new(path)).transpose()?;
    Some(file.and_then(|file| {
        let name = file.file_name().unwrap_or_default().to_string_lossy();
        read_file_with_cancel(file.parent().unwrap_or(&file), &name, opts, cancel)
    }))
}

/// `path` again if it is a file that this session uploaded and sent.
pub(crate) fn claimed_path(store: &Store, session: &str, path: &Path) -> Result<Option<PathBuf>, ToolsError> {
    let ids = store.read_with(|c| {
        let mut q = c.prepare("SELECT id FROM attachment WHERE session_id=?1 AND claimed=1")?;
        let rows = q.query_map([session], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    })?;
    for id in ids {
        let Ok(Some(attachment)) = store.attachment(session, &id) else { continue };
        let owned = attachment.path(store);
        if path != owned {
            continue;
        }
        // Reject symlinks in both the upload directory and file, not just traversal in the filename.
        let root = store.root_dir();
        let expected = std::fs::canonicalize(root)?.join(owned.strip_prefix(root).unwrap_or(&owned));
        if std::fs::canonicalize(&owned).ok() != Some(expected) {
            return Err(ToolsError::InvalidArgument("attachment path is missing or redirected".into()));
        }
        return Ok(Some(owned));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolGateway;
    use harness_store::{attachments::claim_in_tx, StoreConfig};
    use harness_types::{HarnessFeatures, SessionId, WorkspaceId};
    #[test]
    fn only_own_claimed_file_can_be_read_outside_workspace() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(StoreConfig::new(d.path().join("data"))).unwrap();
        let workspace = d.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        s.create_workspace(WorkspaceId::new("w"), workspace.to_str().unwrap(), workspace.to_str().unwrap(), 0).unwrap();
        s.write_with(|tx,_|{for sid in ["a","b"]{tx.execute("INSERT INTO stream(id,kind,last_seq)VALUES(?1,'session',0)",[sid])?;tx.execute("INSERT INTO session(id,workspace_id,title,baseline_tier,active_tier,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)VALUES(?1,'w','x','med','med','mock','m','{}','{}','{}','idle',0,0)",[sid])?;}Ok(())}).unwrap();
        const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x02\0\0\0\x03";
        let note = s.put_attachment("a", "att_a", "notes.txt", "text/plain", b"hello attachment", 1000).unwrap();
        // Sent as an image it would not become a file.
        let picture = s.put_attachment("a", "att_b", "shot.png", "application/octet-stream", PNG, 1000).unwrap();
        let [note, picture] = [note, picture].map(|file| file.path(&s).to_string_lossy().into_owned());
        let mut gw = ToolGateway::new(&workspace, s.clone(), HarnessFeatures::ultra_saver());
        let readable = |gw: &mut ToolGateway| {
            let text = gw.read(&note, ReadOptions::default()).is_ok_and(|read| read.content == "hello attachment");
            let image = gw.call_tool_with_images("read", serde_json::json!({"path": picture}), None);
            assert_eq!(text, image.as_ref().is_ok_and(|(_, images)| images.len() == 1), "{image:?}");
            text
        };
        let attach = |gw: &mut ToolGateway, id: &str| gw.attach_session(WorkspaceId::new("w"), SessionId::new(id));
        attach(&mut gw, "a");
        assert!(!readable(&mut gw), "not sent yet");
        s.write_with(|tx, _| claim_in_tx(tx, "a", &["att_a".into(), "att_b".into()])).unwrap();
        assert!(readable(&mut gw));
        attach(&mut gw, "b");
        assert!(!readable(&mut gw), "sent to another session");
        gw.set_fallback_attachment_session("a".to_owned());
        assert!(readable(&mut gw), "a subagent reads what its parent was sent");
        std::fs::remove_file(&note).unwrap();
        let gone = gw.read(&note, ReadOptions::default()).unwrap_err();
        assert!(gone.to_string().contains("missing or redirected"), "{gone}");
    }
}
