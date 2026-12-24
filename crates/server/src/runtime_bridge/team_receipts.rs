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
    let resolve = |cwd| {
        harness_tools::files::resolve_workspace_path(root, cwd).ok().map(|path| path.abs).filter(|path| path.is_dir())
    };
    resolve(actual).is_some_and(|p| Some(p) == resolve(frozen))
}

pub(super) fn bash(
    job: Option<&ReceiptJob>,
    root: &Path,
    args: &Value,
    execute: impl FnOnce() -> Result<BashResult, ToolsError>,
) -> Result<BashResult, ToolsError> {
    let Some(job) = job else {
        return execute();
    };
    let named = job.store.read_with(|db| team::named_check(db, &job.child, &job.job))?;
    let ticket = if let Some((cmd, cwd)) = named.filter(|(cmd, cwd)| {
        args["cmd"].as_str() == Some(cmd.as_str()) && same_cwd(root, args["cwd"].as_str().unwrap_or("."), cwd)
    }) {
        let (child, id) = (job.child.clone(), job.job.clone());
        job.store.write_with(move |tx, _| team::begin_check(tx, &child, &id, &cmd, &cwd))?
    } else {
        None
    };
    if ticket.is_none()
        && !job.store.read_with(|db| {
            Ok(team::has_green_check(db, &job.child, &job.job)?
                || team::exact_candidate(db, &job.child, &job.job)?.is_some())
        })?
    {
        return execute();
    }
    let mut scan = harness_tools::receipt_facts::WorkspaceScan::default();
    let before = scan.snapshot(root).ok();
    let mut result = execute();
    let after = scan.snapshot(root).ok();
    let changed = before.is_none() || before != after;
    if changed {
        if let Ok(output) = &mut result {
            output.file_changes =
                harness_tools::rebuild_receipt_facts(&harness_tools::receipt_facts::ReceiptRebuildInput {
                    records: Vec::new(),
                    workspace_before: before,
                    workspace_after: after,
                })
                .file_changes;
        }
    }
    if result.as_ref().is_ok_and(|r| r.cleanup_incomplete) || changed {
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

pub(super) fn exact_verify<T>(
    job: Option<&ReceiptJob>,
    root: &Path,
    args: &Value,
    execute: impl FnOnce() -> Result<(Value, T), ToolsError>,
) -> Result<(Value, T), ToolsError> {
    let Some(job) = job else {
        return execute();
    };
    let Some((cwd, profile)) = job.store.read_with(|db| team::exact_check(db, &job.child, &job.job))? else {
        return execute();
    };
    if args["require_exact"].as_bool() != Some(true)
        || args.get("pytest_bin").is_some()
        || args["targets"] != serde_json::json!(profile.targets)
        || args["proof_paths"] != serde_json::json!(profile.proof_paths)
        || !same_cwd(root, args["cwd"].as_str().unwrap_or("."), &cwd)
    {
        // Other checks may be useful to the model, but cannot satisfy this card.
        return execute();
    }
    let (child, id) = (job.child.clone(), job.job.clone());
    let ticket = job.store.write_with(move |tx, _| team::begin_exact_check(tx, &child, &id))?;
    if ticket.is_some()
        && (profile.frozen_fixtures.is_empty()
            || harness_tools::exact_pytest_fixtures(root, &cwd, &profile.targets)? != profile.frozen_fixtures)
    {
        return Err(ToolsError::InvalidArgument(
            "Frozen pytest fixture changed; the team check needs the owner's original test files".to_owned(),
        ));
    }
    let (out, extra) = execute()?;
    if let Some(ticket) = ticket {
        if out["status"] == "passed" && out["exit_code"] == 0 && out["revision"]["state"] == "bound" {
            if let Some(receipt) = out["revision"]["receipt_id"].as_str() {
                let receipt = receipt.to_owned();
                job.store.write_with(move |tx, _| team::save_exact_candidate(tx, &ticket, &receipt))?;
            }
        }
    }
    Ok((out, extra))
}

pub(super) fn current_exact_ticket(store: &Store, root: &Path, child: &str, job: &str) -> Option<team::CheckTicket> {
    let (ticket, handle) = store.read_with(|db| team::exact_candidate(db, child, job)).ok().flatten()?;
    let (cwd, profile) = store.read_with(|db| team::exact_check(db, child, job)).ok().flatten()?;
    let fixtures = harness_tools::exact_pytest_fixtures(root, &cwd, &profile.targets).ok()?;
    (!profile.frozen_fixtures.is_empty()
        && fixtures == profile.frozen_fixtures
        && harness_tools::verification_receipt_is_current(root, child, &handle, store).unwrap_or(false))
    .then_some(ticket)
}

impl super::SessionToolRunner {
    pub(super) fn receipt_job(&self) -> Option<ReceiptJob> {
        self.team_job.as_ref().map(|job| ReceiptJob {
            store: self.store.clone(),
            child: self.session_id.clone(),
            job: job.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::{w11_review_tests::Fixture, *};
    use super::*;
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
        std::fs::write(
            root.join("check.cjs"),
            r#"
            const fs = require('node:fs');
            if (fs.existsSync('mutates')) fs.appendFileSync('checked.txt','!');
            if (fs.existsSync('fails')) process.exitCode = 7;
        "#,
        )
        .unwrap();
        std::fs::write(root.join("other/check.cjs"), "").unwrap();
        store.write_with(move |tx, _| {
            tx.execute("INSERT INTO stream(id,kind) VALUES (?1,'session')", [child])?;
            tx.execute("INSERT INTO session(id,workspace_id,parent_session_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
                VALUES (?1,'isolated',?2,'receipt fixture','test','one','{}','{}','{}','idle',0,0)", (child,&parent))?;
            BackgroundSubagentJob {
                id:id.into(), parent, child:child.into(), call:"dispatch".into(), origin_run:"board".into(),
                team:Some(team::TeamCardSpec { task:"fixture".into(), needs:None,
                    acceptance:Some(team::TeamAcceptance::NamedTest { command:"node check.cjs".into(), cwd:".".into(), exact_pytest:None }) }),
            }.insert(tx, 0)?;
            Ok(())
        }).unwrap();
        let mut runner = SessionToolRunner::new(
            child.into(),
            "isolated".into(),
            root.clone(),
            store.clone(),
            Arc::new(Mutex::new(HarnessFeatures::vanilla_classic())),
            Arc::new(Mutex::new("auto_approve".into())),
            f.service.dispatcher.clone(),
            f.service.permissions.clone(),
        );
        runner.is_subagent = true;
        runner.team_job = Some(id.into());
        let green = || store.read_with(|db| team::has_green_check(db, child, id)).unwrap();
        let call = |n: &str, name: &str, mut v: Value| {
            v["rationale"] = json!("Observe a synthetic acceptance check");
            runner.execute(CallId::new(n), name.into(), v, CancellationToken::new())
        };
        let check = json!({"cmd":"node check.cjs","cwd":"./"});
        assert!(!call("fake", "run_code", json!({"code":"return {exit_code:0};"})).await.is_error);
        assert!(!green(), "a JS object is not an operating system exit");
        for (n, args) in [
            ("wrong-cwd", json!({"cmd":"node check.cjs","cwd":"other"})),
            ("not-exact", json!({"cmd":"node  check.cjs"})),
        ] {
            assert!(!call(n, "bash", args).await.is_error);
            assert!(!green(), "a different cwd or command cannot certify this card");
        }
        assert!(!call("pass", "bash", check.clone()).await.is_error);
        assert!(green());
        assert!(!call("read-only-shell", "bash", json!({"cmd":"node --version"})).await.is_error);
        assert!(green(), "unchanged source digest preserves a passing check");
        let _ = call(
            "shell-edit",
            "bash",
            json!({"cmd":"node -e \"require('fs').writeFileSync('modified.txt','changed');process.exit(3)\""}),
        )
        .await;
        assert_eq!(std::fs::read_to_string(root.join("modified.txt")).unwrap(), "changed");
        assert!(!green(), "a shell can edit before exiting nonzero");
        assert!(
            !call(
                "write-then-test",
                "run_code",
                json!({"code":"await h.write('impl.txt','a'); await h.bash('node check.cjs');"})
            )
            .await
            .is_error
        );
        assert!(green(), "a real host check later in the same JS call counts");
        assert!(
            !call(
                "test-then-write",
                "run_code",
                json!({"code":"await h.bash('node check.cjs'); await h.write('more.txt','b');"})
            )
            .await
            .is_error
        );
        assert!(!green(), "a later inner file write supersedes a real check");
        assert!(!call("nested-shell-write","run_code",json!({"code":r#"await h.bash('node check.cjs'); await h.bash("node -e \"require('fs').writeFileSync('via-shell.txt','later')\""); return {exit_code:0};"#})).await.is_error);
        assert!(root.join("via-shell.txt").is_file());
        assert!(!green());
        std::fs::write(root.join("mutates"), "").unwrap();
        assert!(!call("self-editing-check", "bash", check.clone()).await.is_error);
        assert!(!green(), "test that rewrites workspace source must be rerun on stable input");
        std::fs::remove_file(root.join("mutates")).unwrap();
        assert!(!call("clean-repeat", "bash", check.clone()).await.is_error);
        assert!(green());
        std::fs::write(root.join("fails"), "").unwrap();
        let _ = call("newer-failing-check", "bash", check).await;
        assert!(!green(), "the latest real process exit wins");
    }

    #[cfg(unix)]
    #[harness_fixture_test::test]
    async fn exact_pytest_card_only_accepts_current_frozen_host_ticket() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new();
        let parent = f.create();
        let child = "exact-fixture-child";
        let id = "exact-fixture-job";
        let store = f.service.store.clone();
        let root = f.service.resolve_workspace_path("isolated").unwrap();
        std::fs::write(root.join("impl.py"), "value = 1\n").unwrap();
        let original_test = "def test_value(): assert True\n";
        std::fs::write(root.join("test_owner.py"), original_test).unwrap();
        std::fs::write(root.join("pytest.ini"), "[pytest]\n").unwrap();
        let profile = crate::agy_mcp::team::card_spec(
            "fixture",
            &json!({"acceptance":{
                "kind":"named_test","cwd":".","exact_pytest":{
                    "targets":["test_owner.py::test_value"],"proof_paths":["impl.py"]
                }
            }}),
            &root,
        )
        .unwrap();
        let bin = root.join("strict-pytest-fixture");
        std::fs::write(&bin, r#"#!/bin/sh
printf '%s\n' '============================= test session starts =============================' 'collected 1 item'
if test -f skip_test; then
  printf '%s\n' 'test_owner.py::test_value SKIPPED [100%]' '======================= 1 skipped in 0.01s ======================='
else
  printf '%s\n' 'test_owner.py::test_value PASSED [100%]' '======================= 1 passed in 0.01s ======================='
fi
"#).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        store.write_with(move |tx, _| {
            tx.execute("INSERT INTO stream(id,kind) VALUES (?1,'session')", [child])?;
            tx.execute("INSERT INTO session(id,workspace_id,parent_session_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
                VALUES (?1,'isolated',?2,'exact receipt','test','one','{}','{}','{}','idle',0,0)", (child,&parent))?;
            BackgroundSubagentJob { id:id.into(), parent, child:child.into(), call:"dispatch".into(),
                origin_run:"board".into(), team:Some(profile) }.insert(tx, 0)?;
            Ok(())
        }).unwrap();
        let receipt_job = ReceiptJob { store: store.clone(), child: child.into(), job: id.into() };
        let mut features = HarnessFeatures::vanilla_classic();
        features.targeted_verify = true;
        let mut gw = harness_tools::ToolGateway::new(&root, store.clone(), features);
        gw.attach_session(harness_types::WorkspaceId::new("isolated"), harness_types::SessionId::new(child));
        gw.set_pytest_bin(Some("./strict-pytest-fixture".into()));
        let frozen =
            json!({"require_exact":true,"cwd":".","targets":["test_owner.py::test_value"],"proof_paths":["impl.py"]});
        let mut run = |claim: &Value| {
            exact_verify(Some(&receipt_job), &root, claim, || {
                gw.call_tool("verify_targets", frozen.clone()).map(|result| (result, ()))
            })
        };
        let current = || current_exact_ticket(&store, &root, child, id);
        let green = || store.read_with(|db| team::has_green_check(db, child, id)).unwrap();

        assert!(store.read_with(|db| team::named_check(db, child, id)).unwrap().is_none());
        assert!(
            store
                .write_with(|tx, _| team::begin_check(tx, child, id, "pytest · 1 exact case(s)", "."))
                .unwrap()
                .is_none(),
            "Bash exit alone cannot satisfy an exact card"
        );
        let mut override_bin = frozen.clone();
        override_bin["pytest_bin"] = json!("custom-wrapper");
        assert_eq!(run(&override_bin).unwrap().0["status"], "passed");
        assert!(current().is_none(), "no candidate for a caller-supplied executable");
        let mut wrong = frozen.clone();
        wrong["proof_paths"] = json!(["other.py"]);
        assert_eq!(run(&wrong).unwrap().0["status"], "passed");
        assert!(current().is_none(), "only the frozen file scope counts");

        assert_eq!(run(&frozen).unwrap().0["status"], "passed");
        assert!(current().is_some() && !green(), "passing is provisional until settlement");
        std::fs::write(root.join("pytest.ini"), "[pytest]\naddopts=-q\n").unwrap();
        assert!(current().is_none());
        assert!(run(&frozen).unwrap_err().to_string().contains("Frozen pytest fixture changed"));
        std::fs::write(root.join("pytest.ini"), "[pytest]\n").unwrap();
        assert_eq!(run(&frozen).unwrap().0["status"], "passed");
        let shell = harness_tools::ToolGateway::new(&root, store.clone(), HarnessFeatures::vanilla_classic());
        for (cmd, still_current) in [("echo hello", true), ("echo note > more.txt", false)] {
            let execute = shell.prepare_bash_call(json!({"cmd":cmd}), None).unwrap();
            bash(Some(&receipt_job), &root, &json!({"cmd":cmd}), execute).unwrap();
            assert_eq!(current().is_some(), still_current);
        }
        assert_eq!(run(&frozen).unwrap().0["status"], "passed");
        std::fs::write(root.join("skip_test"), "fixture switch").unwrap();
        assert_eq!(run(&frozen).unwrap().0["status"], "incomplete");
        assert!(current().is_none(), "a later skipped check supersedes the previous pass");
        std::fs::remove_file(root.join("skip_test")).unwrap();

        assert_eq!(run(&frozen).unwrap().0["status"], "passed");
        std::fs::write(root.join("impl.py"), "value = 2\n").unwrap();
        assert!(current().is_none(), "external changes make even a real receipt stale");
        std::fs::write(root.join("test_owner.py"), "def test_value(): pass\n").unwrap();
        assert!(run(&frozen).unwrap_err().to_string().contains("Frozen pytest fixture changed"));
        assert!(current().is_none());
        std::fs::write(root.join("test_owner.py"), original_test).unwrap();

        assert_eq!(run(&frozen).unwrap().0["status"], "passed");
        let ticket = current().expect("host checked current, frozen evidence");
        receipt_job.record_write().unwrap();
        store.write_with(move |tx, _| team::finish_check(tx, &ticket, Some(0))).unwrap();
        assert!(!green(), "an intervening tracked write wins over settlement using an older ticket");
        assert_eq!(run(&frozen).unwrap().0["status"], "passed");
        let ticket = current().unwrap();
        store.write_with(move |tx, _| team::finish_check(tx, &ticket, Some(0))).unwrap();
        assert!(green());
        f.shutdown().await;
    }
}
