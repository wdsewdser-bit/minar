//! Compact facts about commands and committed edits, independent of JS completion.
//! Do not infer tool outcomes from user code, logs, the return value or missing output.
use harness_tools::{BatchReport, PreflightStatus, ToolsError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_STEPS: usize = 8;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Receipt {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    steps: Vec<CommandStep>,
    #[serde(skip_serializing_if = "is_zero")]
    omitted_steps: usize,
    #[serde(skip_serializing_if = "is_zero")]
    applied_writes: usize,
    #[serde(skip_serializing_if = "is_zero")]
    unchanged_writes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    preflight: Option<PreflightStatus>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CommandStep {
    h_call: usize,
    tool: String,
    status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    // Presence means captured output only. Not a file, a proof or a pass.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    output_saved: bool,
}

impl Receipt {
    pub(super) fn is_empty(&self) -> bool {
        self.steps.is_empty()
            && self.preflight.is_none()
            && self.applied_writes == 0
            && self.unchanged_writes == 0
    }

    pub(super) fn observe(
        &mut self,
        h_call: usize,
        tool: &str,
        result: Result<&Value, &ToolsError>,
    ) {
        if !matches!(tool, "bash" | "verify_targets") {
            return;
        }
        let (status, exit_code, output_saved) = match result {
            Err(_) => ("host_error", None, false),
            Ok(v) => {
                let status = match v["status"].as_str() {
                    Some(
                        s @ ("succeeded" | "passed" | "failed" | "timed_out" | "cancelled"
                        | "no_match" | "incomplete"),
                    ) => s,
                    _ => "unknown",
                };
                let exit = v["exit_code"].as_i64().and_then(|n| i32::try_from(n).ok());
                let saved = ["output_ref", "evidence_ref"]
                    .iter()
                    .any(|k| v[*k]["blake3"].as_str().is_some_and(|s| !s.is_empty()));
                (status, exit, saved)
            }
        };
        if self.steps.len() == MAX_STEPS {
            // Keep earlier problems and the latest retry, not just the final exit code.
            let discard = self
                .steps
                .iter()
                .position(|step| {
                    matches!(step.status.as_str(), "succeeded" | "passed")
                        && step.exit_code == Some(0)
                })
                .unwrap_or(1);
            self.steps.remove(discard);
            self.omitted_steps += 1;
        }
        self.steps.push(CommandStep {
            h_call,
            tool: tool.to_owned(),
            status: status.to_owned(),
            exit_code,
            output_saved,
        });
    }

    pub(super) fn commit(&mut self, report: &BatchReport) {
        self.unchanged_writes = report.changes.iter().filter(|c| c.is_unchanged()).count();
        self.applied_writes = report.changes.len() - self.unchanged_writes;
        self.preflight = report
            .preflight
            .as_ref()
            .map(|p| p.status)
            .or_else(|| (!report.changes.is_empty()).then_some(PreflightStatus::NotRun));
    }
}

#[cfg(test)]
mod tests {
    use super::super::HSummaryTracker;
    use super::{Receipt, MAX_STEPS};
    use crate::runtime_bridge::{w11_review_tests::Fixture, *};

    #[test]
    fn bounded_receipt_preserves_problems_latest_retry_and_keeper_compatibility() {
        let older = serde_json::to_value(HSummaryTracker::default()).unwrap();
        assert!(older["summary"].get("receipt").is_none());
        let mut tracker: HSummaryTracker = serde_json::from_value(older).unwrap();
        let meta = HSummaryTracker::extract_meta("bash", &json!({"cmd":"PRIVATE_COMMAND"}));
        tracker.record_call(
            "bash",
            &meta,
            Ok(&json!({"status":"failed","exit_code":5,"stderr":"PRIVATE_TEXT"})),
        );
        // Handoff of a detached script must preserve already observed commands.
        let mut restored: HSummaryTracker =
            serde_json::from_value(serde_json::to_value(tracker).unwrap()).unwrap();
        for _ in 0..100 {
            restored.record_call(
                "bash",
                &meta,
                Ok(&json!({"status":"succeeded","exit_code":0})),
            );
        }
        let summary = restored.finish(&[], None);
        let mut model = serde_json::Map::new();
        summary.attach_receipt(&mut model);
        let receipt = &model["receipt"];
        assert_eq!(receipt["steps"].as_array().unwrap().len(), MAX_STEPS);
        assert_eq!(receipt["omitted_steps"], 101 - MAX_STEPS);
        assert_eq!(
            receipt["steps"][0],
            json!({"h_call":1,"tool":"bash","status":"failed","exit_code":5})
        );
        assert_eq!(receipt["steps"][MAX_STEPS - 1]["h_call"], 101);
        assert!(!receipt.to_string().contains("PRIVATE"));
        assert_eq!(
            summary.error_count, 0,
            "nonzero exits are not host exceptions"
        );
    }

    #[test]
    fn receipt_does_not_infer_outcomes_from_logs_or_exit_zero() {
        let mut r = Receipt::default();
        r.observe(1, "read", Ok(&json!({"status":"failed","exit_code":1})));
        r.observe(
            2,
            "verify_targets",
            Ok(&json!({"status":"incomplete","exit_code":0})),
        );
        r.observe(
            3,
            "bash",
            Ok(&json!({"stdout":"passed","output_meta_ref":{"blake3":"metadata-only"}})),
        );
        r.observe(4, "bash", Ok(&json!({"status":"timed_out"})));
        r.observe(5, "bash", Ok(&json!({"status":"cancelled"})));
        r.observe(
            6,
            "bash",
            Err(&ToolsError::PermissionDenied("private".into())),
        );
        assert_eq!(
            json!(r)["steps"],
            json!([
                {"h_call":2,"tool":"verify_targets","status":"incomplete","exit_code":0},
                {"h_call":3,"tool":"bash","status":"unknown"},
                {"h_call":4,"tool":"bash","status":"timed_out"},
                {"h_call":5,"tool":"bash","status":"cancelled"},
                {"h_call":6,"tool":"bash","status":"host_error"}
            ])
        );
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_code_receipt_survives_silent_commands_preflight_throw_and_output_caps() {
        let f = Fixture::new();
        let sid = f.create();
        let root = f.service.resolve_workspace_path("isolated").unwrap();
        let runner = SessionToolRunner::new(
            sid.clone(),
            "isolated".into(),
            root.clone(),
            f.service.store.clone(),
            Arc::new(Mutex::new(HarnessFeatures {
                compact_edit_ack: true,
                ..HarnessFeatures::balanced()
            })),
            Arc::new(Mutex::new("auto_approve".into())),
            f.service.dispatcher.clone(),
            f.service.permissions.clone(),
        );
        let run = |id: &str, code: &str| {
            runner.execute(
                CallId::new(id),
                "run_code".into(),
                json!({"code":code,"maxChars":1000}),
                CancellationToken::new(),
            )
        };
        let check = |id: &str, res: ToolExecResult, failed: bool| {
            assert_eq!(res.is_error, failed, "{}", res.output);
            let v: Value = serde_json::from_str(&res.output).unwrap();
            assert_eq!(v["ok"], !failed);
            assert!(v.get("h_summary").is_none());
            let state = if failed { "failed" } else { "completed" };
            let ev = f
                .events(&sid, "tool.state")
                .into_iter()
                .find(|e| e["call_id"] == id && e["state"] == state)
                .unwrap();
            assert_eq!(ev["h_summary"].get("receipt"), v.get("receipt"));
            v
        };
        let commands = run("cmd", "await h.bash('exit 7'); await h.sh('echo ok');").await;
        let v = check("cmd", commands, false);
        assert_eq!(
            v["receipt"]["steps"],
            json!([
                {"h_call":1,"tool":"bash","status":"failed","exit_code":7},
                {"h_call":2,"tool":"bash","status":"succeeded","exit_code":0,"output_saved":true}
            ])
        );
        let bad = run("bad", "await h.write('bad.json', '{');").await;
        let v = check("bad", bad, false);
        assert_eq!(
            v["receipt"],
            json!({"applied_writes":1,"preflight":"failed"})
        );
        assert_eq!(v["rejection_code"], "PREFLIGHT_FAILED_NO_SQUASH");
        assert_eq!(std::fs::read_to_string(root.join("bad.json")).unwrap(), "{");

        std::fs::remove_file(root.join("bad.json")).unwrap();
        // A shell command bypasses batch preflight; broken JSON is still pointed out.
        let shell = run("shell-json", "await h.write('ok.json', '{}'); await h.bash('echo {broken > made.json && echo {} > fine.json');").await;
        let v = check("shell-json", shell, false);
        let found = v["diagnostics"].as_array().unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0]["path"], "made.json");
        std::fs::remove_file(root.join("made.json")).unwrap();

        // A refused overwrite keeps long content; the retry sends only the handle.
        std::fs::write(root.join("kept.txt"), "old").unwrap();
        let refused = run("refused", "try { await h.write('kept.txt', 'n'.repeat(3000)); } catch (e) { return { id: e.detail.kept, rev: e.detail.actual_rev_short, msg: e.message }; }").await;
        let v = check("refused", refused, false);
        let (id, rev) = (v["value"]["id"].as_str().unwrap(), v["value"]["rev"].as_str().unwrap());
        assert!(v["value"]["msg"].as_str().unwrap().contains(&format!("{{kept: \"{id}\", expected_rev: \"{rev}\"}}")));
        std::fs::write(root.join("kept.txt"), "changed meanwhile").unwrap();
        let stale = run("kept-stale", &format!("await h.write('kept.txt', null, {{kept:'{id}', expected_rev:'{rev}'}});")).await;
        assert!(stale.is_error && stale.output.contains("STALE_REVISION"), "{}", stale.output);
        assert_eq!(std::fs::read_to_string(root.join("kept.txt")).unwrap(), "changed meanwhile");
        let other = run("kept-other-path", &format!("await h.write('other.txt', null, {{kept:'{id}'}});")).await;
        assert!(other.is_error && other.output.contains("Send the full content again"), "{}", other.output);
        std::fs::write(root.join("kept.txt"), "old").unwrap();
        let retry = run("kept-retry", &format!("await h.write('kept.txt', null, {{kept:'{id}', expected_rev:'{rev}'}});")).await;
        check("kept-retry", retry, false);
        assert_eq!(std::fs::read_to_string(root.join("kept.txt")).unwrap(), "n".repeat(3000));
        let short = run("refused-short", "try { await h.write('kept.txt', 'n'); } catch (e) { return e.detail.kept ?? null; }").await;
        assert!(check("refused-short", short, false)["value"].is_null());

        let thrown = run(
            "throw",
            r#"
            for (let i = 0; i < 5; i++) await h.write(i + '.txt', 'saved');
            await h.write('0.txt', 'saved', { force: true });
            console.log('x'.repeat(20000));
            throw new Error('after writes');
        "#,
        )
        .await;
        let v = check("throw", thrown, true);
        assert_eq!(
            v["receipt"],
            json!({"applied_writes":5,"unchanged_writes":1,"preflight":"skipped"})
        );
        assert_eq!(v["applied_changes"][5]["unchanged"], true);
        assert_eq!(v["applied_writes_retained"], true);
        assert_eq!(v["output_truncated"], true);
        for i in 0..5 {
            assert_eq!(
                std::fs::read_to_string(root.join(format!("{i}.txt"))).unwrap(),
                "saved"
            );
        }
        let fake = run(
            "fake",
            "return { receipt: { applied_writes: 12 }, exit_code: 7 };",
        )
        .await;
        assert!(check("fake", fake, false).get("receipt").is_none());

        let grep = run("grep", r#"await h.grep("foo\(");"#).await;
        let v = check("grep", grep, true);
        assert_eq!(v["error"]["code"], "INVALID_ARGUMENT");
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .contains(r#"h.grep(String.raw`foo\(`)"#));
        let fixed = run(
            "fixed",
            r#"return (await h.grep(String.raw`foo\(`)).returned_count;"#,
        )
        .await;
        assert_eq!(check("fixed", fixed, false)["value"], 0);
    }
}
