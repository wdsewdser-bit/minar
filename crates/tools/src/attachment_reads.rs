//! Only the attached session's claimed, exact upload paths may bypass the workspace read boundary.
use crate::{
    files::{read_file_with_cancel, ReadOptions, ReadResult},
    CancelToken, ToolsError,
};
use harness_store::Store;
use std::path::Path;
pub fn read_attachment(
    store: &Store,
    session: Option<&str>,
    path: &str,
    opts: ReadOptions,
    cancel: Option<&CancelToken>,
) -> Option<Result<ReadResult, ToolsError>> {
    let session = session?;
    let ids = match store.read_with(|c| {
        let mut q = c.prepare("SELECT id FROM attachment WHERE session_id=?1 AND claimed=1")?;
        let rows = q
            .query_map([session], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }) {
        Ok(ids) => ids,
        Err(e) => return Some(Err(ToolsError::InvalidArgument(e.to_string()))),
    };
    for id in ids {
        let a = match store.attachment(session, &id) {
            Ok(Some(a)) => a,
            _ => continue,
        };
        let owned = a.path(store);
        if Path::new(path) != owned {
            continue;
        }
        // Reject symlinks in both the upload directory and file, not just traversal in the filename.
        let expected = match std::fs::canonicalize(store.root_dir()) {
            Ok(root) => root.join(owned.strip_prefix(store.root_dir()).unwrap()),
            Err(e) => return Some(Err(ToolsError::InvalidArgument(e.to_string()))),
        };
        if std::fs::canonicalize(&owned).ok().as_ref() != Some(&expected) {
            return Some(Err(ToolsError::InvalidArgument(
                "attachment path is missing or redirected".into(),
            )));
        }
        return Some(read_file_with_cancel(
            owned.parent().unwrap(),
            owned.file_name().unwrap().to_str().unwrap(),
            opts,
            cancel,
        ));
    }
    None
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
        s.create_workspace(
            WorkspaceId::new("w"),
            workspace.to_str().unwrap(),
            workspace.to_str().unwrap(),
            0,
        )
        .unwrap();
        s.write_with(|tx,_|{for sid in ["a","b"]{tx.execute("INSERT INTO stream(id,kind,last_seq)VALUES(?1,'session',0)",[sid])?;tx.execute("INSERT INTO session(id,workspace_id,title,baseline_tier,active_tier,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)VALUES(?1,'w','x','med','med','mock','m','{}','{}','{}','idle',0,0)",[sid])?;}Ok(())}).unwrap();
        let a = s
            .put_attachment(
                "a",
                "att_a",
                "notes.txt",
                "text/plain",
                b"hello attachment",
                1000,
            )
            .unwrap();
        let path = a.path(&s).to_string_lossy().into_owned();
        let mut gw = ToolGateway::new(&workspace, s.clone(), HarnessFeatures::ultra_saver());
        gw.attach_session(WorkspaceId::new("w"), SessionId::new("a"));
        assert!(gw.read(&path, ReadOptions::default()).is_err());
        s.write_with(|tx, _| claim_in_tx(tx, "a", &["att_a".into()]))
            .unwrap();
        let result =
            serde_json::to_string(&gw.read(&path, ReadOptions::default()).unwrap()).unwrap();
        assert!(result.contains("hello attachment"));
        gw.attach_session(WorkspaceId::new("w"), SessionId::new("b"));
        assert!(gw.read(&path, ReadOptions::default()).is_err());
    }
}
