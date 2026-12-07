//! Host observations for the frozen check on a named Ultra card. These never use a
//! JS return value or the model-visible (possibly abbreviated) tool response.
use harness_store::{team, Store};
use harness_tools::{BashResult, ExecStatus, ToolsError};
use serde_json::Value;
use std::path::Path;

#[derive(Clone)]
pub(super) struct ReceiptJob {
    pub store: Store,
    pub child: String,
    pub job: String,
}

impl ReceiptJob {
    pub fn record_write(&self) -> Result<(), ToolsError> {
        let (child, job) = (self.child.clone(), self.job.clone());
        Ok(self.store.write_with(move |tx, _| team::record_write(tx, &child, &job))?)
    }
}

fn same_cwd(root: &Path, actual: &str, frozen: &str) -> bool {
    let resolve = |cwd| harness_tools::files::resolve_workspace_path(root, cwd).ok()
        .map(|path| path.abs).filter(|path| path.is_dir());
    resolve(actual).is_some_and(|p| Some(p) == resolve(frozen))
}

// The existing source-tree snapshot omits generated files (target, node_modules etc.).
// Keep only its digest, and only scan a shell that can establish or invalidate a green.
fn source_digest(root: &Path) -> Option<String> {
    harness_tools::capture_workspace_snapshot(root).ok().map(|s| s.tree_blake3)
}

pub(super) fn bash(
    job: Option<&ReceiptJob>, root: &Path, args: &Value,
    execute: impl FnOnce() -> Result<BashResult, ToolsError>,
) -> Result<BashResult, ToolsError> {
    let Some(job) = job else { return execute(); };
    let Some((cmd, cwd)) = job.store.read_with(|db| team::named_check(db, &job.child, &job.job))?
        else { return execute(); };
    let matches = args["cmd"].as_str() == Some(cmd.as_str())
        && same_cwd(root, args["cwd"].as_str().unwrap_or("."), &cwd);
    let ticket = if matches {
        let (child, id) = (job.child.clone(), job.job.clone());
        job.store.write_with(move |tx, _| team::begin_check(tx, &child, &id, &cmd, &cwd))?
    } else { None };
    if ticket.is_none() && !job.store.read_with(|db| team::has_green_check(db, &job.child, &job.job))? {
        return execute();
    }
    let before = source_digest(root);
    let result = execute();
    if result.as_ref().is_ok_and(|r| r.cleanup_incomplete) || before.is_none() || before != source_digest(root) {
        // Nonzero/cancelled commands can also write before they terminate. An
        // unreadable tree is not evidence that the successful check is current.
        job.record_write()?;
    }
    if let Some(ticket) = ticket {
        let exit = result.as_ref().ok().and_then(|r| match r.status {
            ExecStatus::Succeeded | ExecStatus::Failed => r.exit_code,
            ExecStatus::TimedOut | ExecStatus::Cancelled => None,
        });
        job.store.write_with(move |tx, _| team::finish_check(tx, &ticket, exit))?;
    }
    result
}

impl super::SessionToolRunner {
    pub(super) fn receipt_job(&self) -> Option<ReceiptJob> {
        self.team_job.as_ref().map(|job| ReceiptJob {
            store: self.store.clone(), child: self.session_id.clone(), job: job.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{w11_review_tests::Fixture, *};
    use harness_store::job_notifications::BackgroundSubagentJob;

    // Actual gateway process and run_code IPC, not a script-provided "exit_code".
    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn named_check_orders_inner_tools_and_invalidates_shell_source_changes() {
        let f = Fixture::new();
        let parent = f.create();
        let child = "test-receipt-child";
        let id = "test-receipt-job";
        let store = &f.service.store;
        let root = f.service.resolve_workspace_path("isolated").unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::write(root.join("check.cjs"), r#"
            const fs = require('node:fs');
            if (fs.existsSync('mutates')) fs.appendFileSync('checked.txt','!');
            if (fs.existsSync('fails')) process.exitCode = 7;
        "#).unwrap();
        std::fs::write(root.join("other/check.cjs"), "").unwrap();
        store.write_with(move |tx, _| {
            tx.execute("INSERT INTO stream(id,kind) VALUES (?1,'session')", [child])?;
            tx.execute("INSERT INTO session(id,workspace_id,parent_session_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
                VALUES (?1,'isolated',?2,'receipt fixture','test','one','{}','{}','{}','idle',0,0)", (child,&parent))?;
            BackgroundSubagentJob {
                id:id.into(), parent, child:child.into(), call:"dispatch".into(), origin_run:"board".into(),
                team:Some(team::TeamCardSpec { task:"fixture".into(), needs:None,
                    acceptance:Some(team::TeamAcceptance::NamedTest { command:"node check.cjs".into(), cwd:".".into() }) }),
            }.insert(tx, 0)?;
            Ok(())
        }).unwrap();
        let mut runner = SessionToolRunner::new(child.into(), "isolated".into(), root.clone(), store.clone(),
            Arc::new(Mutex::new(HarnessFeatures::vanilla_classic())), Arc::new(Mutex::new("auto_approve".into())),
            f.service.dispatcher.clone(), f.service.permissions.clone());
        runner.is_subagent = true;
        runner.team_job = Some(id.into());
        let green = || store.read_with(|db| team::has_green_check(db, child, id)).unwrap();
        let call = |n:&str, name:&str, mut v:Value| {
            v["rationale"] = json!("Observe a synthetic acceptance check");
            runner.execute(CallId::new(n),name.into(),v,CancellationToken::new())
        };
        let check = json!({"cmd":"node check.cjs","cwd":"./"});
        assert!(!call("fake","run_code",json!({"code":"return {exit_code:0};"})).await.is_error);
        assert!(!green(), "a JS object is not an operating system exit");
        for (n,args) in [("wrong-cwd",json!({"cmd":"node check.cjs","cwd":"other"})),
            ("not-exact",json!({"cmd":"node  check.cjs"}))] {
            assert!(!call(n,"bash",args).await.is_error);
            assert!(!green(), "a different cwd or command cannot certify this card");
        }
        assert!(!call("pass","bash",check.clone()).await.is_error);
        assert!(green());
        assert!(!call("read-only-shell","bash",json!({"cmd":"node --version"})).await.is_error);
        assert!(green(), "unchanged source digest preserves a passing check");
        let _ = call("shell-edit","bash",json!({"cmd":"node -e \"require('fs').writeFileSync('modified.txt','changed');process.exit(3)\""})).await;
        assert_eq!(std::fs::read_to_string(root.join("modified.txt")).unwrap(),"changed");
        assert!(!green(), "a shell can edit before exiting nonzero");
        assert!(!call("write-then-test","run_code",json!({"code":"await h.write('impl.txt','a'); await h.bash('node check.cjs');"})).await.is_error);
        assert!(green(), "a real host check later in the same JS call counts");
        assert!(!call("test-then-write","run_code",json!({"code":"await h.bash('node check.cjs'); await h.write('more.txt','b');"})).await.is_error);
        assert!(!green(), "a later inner file write supersedes a real check");
        assert!(!call("nested-shell-write","run_code",json!({"code":r#"await h.bash('node check.cjs'); await h.bash("node -e \"require('fs').writeFileSync('via-shell.txt','later')\""); return {exit_code:0};"#})).await.is_error);
        assert!(root.join("via-shell.txt").is_file());
        assert!(!green());
        std::fs::write(root.join("mutates"), "").unwrap();
        assert!(!call("self-editing-check","bash",check.clone()).await.is_error);
        assert!(!green(), "test that rewrites workspace source must be rerun on stable input");
        std::fs::remove_file(root.join("mutates")).unwrap();
        assert!(!call("clean-repeat","bash",check.clone()).await.is_error);
        assert!(green());
        std::fs::write(root.join("fails"), "").unwrap();
        let _ = call("newer-failing-check","bash",check).await;
        assert!(!green(), "the latest real process exit wins");
    }
}
