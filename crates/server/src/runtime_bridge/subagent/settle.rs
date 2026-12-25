//! The end of a delegation: what the caller reads, what the cards show, and what is released.

use super::*;
use harness_runtime::RUN_FINISHED_REASON_ASK_PREFIX;

/// What is known about a delegation before its child ends. A hot switch hands it on as JSON.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Terminal {
    pub call_id: CallId,
    pub resolved_tier: Tier,
    pub resolved_provider: Option<String>,
    pub resolved_model: Option<String>,
    pub readonly: bool,
    pub automatic: bool,
    pub trigger: String,
    pub trigger_reason: Option<String>,
    pub actual_context: String,
    pub context_fallback_reason: Option<String>,
    pub child_name: String,
    pub task_summary: String,
    pub usage_request_key: String,
    pub dispatched_child: Option<String>,
    pub done_when: Option<String>,
}

impl api::Report {
    /// Stopped by someone, not by its own time limit.
    fn stopped(&self) -> bool {
        self.cancelled && !self.timed_out
    }

    /// A child that waits for an answer ended its run with the question.
    pub(super) fn question(&self) -> Option<&str> {
        let reason = self.raw_error.as_deref().or(self.output.as_ref().err().map(String::as_str))?;
        reason.strip_prefix(RUN_FINISHED_REASON_ASK_PREFIX).filter(|_| !self.cancelled && !self.timed_out)
    }

    /// Makes the question the report.
    fn take_question(&mut self) -> bool {
        let Some(question) = self.question().map(str::to_owned) else { return false };
        (self.output, self.raw_error, self.partial) = (Ok(question), None, false);
        true
    }
}

/// How a child ended, in the words of its caller.
struct Verdict {
    status: &'static str,
    /// The child stopped at a window limit and can go on.
    paused: bool,
    error: Option<String>,
    /// The short form of the error for the cards.
    failure_reason: Option<String>,
}

impl Verdict {
    /// The child asked something and waits for the answer.
    const WAITING: Self = Self { status: "waiting", paused: false, error: None, failure_reason: None };
}

struct Settled {
    result: ToolExecResult,
    meta: SubagentRunMeta,
    /// More work for the child is likely, so its cache is worth keeping.
    keep_cache: bool,
    /// The background job has ended with this call, so its lead gets a notice.
    wake: bool,
}

impl SessionToolRunner {
    /// Settles a delegation: the residents of a stopped lead first, then the records, then what the child held.
    pub(super) async fn finish_delegation(
        &self,
        terminal: Terminal,
        report: api::Report,
        live_guard: Option<ChildGuard>,
        bg_job: Option<&subagent_background::Job>,
        duration_ms: u64,
    ) -> (ToolExecResult, SubagentRunMeta) {
        if let (Some(job), Some(guard)) = (bg_job.filter(|_| report.stopped()), &live_guard) {
            let kind = self.store.read_with(|db| harness_store::team::kind_for_card(db, &job.child));
            if kind.ok().flatten() == Some(TeamKind::Lead) {
                guard.child.registry.stop_residents(&self.store, &job.id).await;
            }
        }
        let resident = live_guard.as_ref().is_some_and(|guard| guard.child.resident);
        let (runner, job) = (self.clone(), bg_job.cloned());
        let settled = off_worker(move || runner.settle(terminal, report, job.as_ref(), resident, duration_ms)).await;
        if let Some(mut guard) = live_guard {
            guard.child.keep_cache |= settled.wake && settled.keep_cache;
            let registry = guard.child.registry.clone();
            guard.close().await;
            if settled.wake {
                registry.bridge_mcp().wake_jobs(&self.session_id);
            }
        }
        (settled.result, settled.meta)
    }

    /// Records the end of a child and words the result. Reads and writes the database.
    fn settle(
        &self,
        terminal: Terminal,
        mut report: api::Report,
        job: Option<&subagent_background::Job>,
        resident: bool,
        duration_ms: u64,
    ) -> Settled {
        let asks = report.take_question();
        let (stopped, is_error) = (report.stopped(), report.output.is_err());
        let verdict =
            if asks { Verdict::WAITING } else { self.verdict(&report, job, terminal.resolved_model.as_deref()) };
        if let Some(child) = &terminal.dispatched_child {
            self.remember_rollover_context(child, verdict.paused, terminal.done_when.as_deref());
        }
        let output = report.output.unwrap_or_else(delegation_failed);
        let (mut parent_output, report_handle, output_truncated) =
            parent_report(&self.store, &self.session_id, &output);
        parent_output.push_str(&message::unread_note(&report.unread));
        let now = auth::now_ms();
        let shared = json!({
            "call_id": terminal.call_id,
            "tier": terminal.resolved_tier,
            "provider": terminal.resolved_provider,
            "model": terminal.resolved_model,
            "readonly": terminal.readonly,
            "automatic": terminal.automatic,
            "trigger": terminal.trigger,
            "trigger_reason": terminal.trigger_reason,
            "duration_ms": duration_ms,
            "summary": (!is_error).then(|| bounded(&output, 2000)),
            "output_truncated": output_truncated,
            "report_handle": report_handle,
            "error": verdict.error,
            "failure_reason": verdict.failure_reason,
            "status": verdict.status,
            "subagent_name": (!terminal.child_name.is_empty()).then_some(&terminal.child_name),
            "task_summary": terminal.task_summary,
            "usage": report.usage,
            "usage_partial": report.usage_is_partial,
            "actual_model": report.actual_model,
            "usage_request_key": terminal.usage_request_key,
            "child_id": terminal.dispatched_child,
            "child_session": report.child_session,
            "timed_out": report.timed_out,
            "partial": report.partial,
        });
        let observe = |kind: &str, payload: Value| {
            observe_event(&self.dispatcher, &self.session_id, kind, None, payload, None, now);
        };
        let mut event = shared.clone();
        event["context"] = json!(terminal.actual_context);
        event["context_fallback_reason"] = json!(terminal.context_fallback_reason);
        let mut wake = false;
        if let Some(job) = job {
            // The stored job says "cancelled" where the caller reads "interrupted".
            let state = if stopped { "cancelled" } else { verdict.status };
            let ticket = (state == "succeeded")
                .then(|| team_receipts::current_exact_ticket(&self.store, &self.workspace_root, &job.child, &job.id));
            let (changes, ticket) = (report.changes, ticket.flatten());
            wake =
                subagent_background::finish(job, &self.dispatcher, state, event, &parent_output, changes, now, ticket)
                    .unwrap_or_else(|error| {
                        eprintln!("background subagent {} could not persist completion: {error}", job.child);
                        false
                    });
            if wake && resident {
                self.resident_board_changed();
            }
        } else {
            event["output"] = json!(parent_output);
            if stopped {
                event["state"] = json!("cancelled");
            }
            // A partial report is a completed tool result; the status still describes the child.
            observe(if is_error || stopped { "subagent.failed" } else { "subagent.completed" }, event);
        }
        if job.is_none() || wake {
            let failed = is_error || (job.is_some() && matches!(verdict.status, "failed" | "paused"));
            let mut card = shared;
            card["name"] = json!("subagent");
            card["state"] = json!(if stopped {
                "cancelled"
            } else if failed {
                "failed"
            } else {
                "completed"
            });
            card["background"] = json!(job.is_some());
            card["effect_class"] = json!(if terminal.readonly { "read" } else { "exec" });
            card["output"] = json!(parent_output);
            observe("tool.state", card);
        }
        if let Some(child) = &terminal.dispatched_child {
            if let Err(error) = quota_automation::team::settle(&self.store, child, verdict.status) {
                eprintln!("team quota settlement for {child}: {error}");
            }
        }
        if asks {
            let child = terminal.dispatched_child.as_ref().filter(|_| terminal.child_name.is_empty());
            let reply = subagent_background::how_to_reply(child.unwrap_or(&terminal.child_name));
            parent_output.push_str(&format!("\n\n[subagent_question: it waits for your answer; reply with {reply}]"));
        }
        let text = self.with_child_identity(parent_output, &terminal, report.resume_fallback_reason.as_deref());
        Settled {
            result: ToolExecResult {
                is_error,
                applied_file_changes: report.changes,
                ..ToolExecResult::ok_readonly(text)
            },
            meta: SubagentRunMeta {
                request_key: terminal.usage_request_key,
                duration_ms,
                usage: report.usage,
                timed_out: report.timed_out,
                partial: report.partial,
            },
            keep_cache: matches!(verdict.status, "succeeded" | "waiting"),
            wake,
        }
    }

    fn verdict(&self, report: &api::Report, job: Option<&subagent_background::Job>, model: Option<&str>) -> Verdict {
        let (stopped, raw) = (report.stopped(), report.raw_error.as_deref());
        let ended = !report.cancelled && !report.timed_out;
        let paused = ended && raw.is_some_and(|raw| raw.contains(harness_runtime::rollover::ROLLOVER_PAUSE_PREFIX));
        let quota_checkpoint = ended
            && report.output.is_ok()
            && raw.is_none()
            && job.is_some_and(|job| quota_automation::team::checkpointed(&self.store, &job.child).unwrap_or(false));
        let status = if stopped {
            "interrupted"
        } else if paused || quota_checkpoint {
            "paused"
        } else if report.timed_out || report.output.is_err() || raw.is_some() {
            "failed"
        } else {
            "succeeded"
        };
        let error = report
            .output
            .as_ref()
            .err()
            .map(String::as_str)
            .or(raw)
            .or_else(|| {
                quota_checkpoint
                    .then_some("Paused for the quota: the open work is kept, its owner goes on after the reset.")
            })
            .or_else(|| report.timed_out.then_some(CHILD_TIMED_OUT));
        let failure_reason = (status != "succeeded").then(|| {
            let model = report.actual_model.as_deref().or(model);
            subagent_background::failure_reason(
                error.unwrap_or("The subagent did not finish"),
                model,
                report.timed_out,
                stopped,
            )
        });
        Verdict { status, paused, error: error.map(str::to_owned), failure_reason }
    }

    /// The report with what the caller needs to name, read and continue the child.
    fn with_child_identity(&self, mut text: String, terminal: &Terminal, resume_fallback: Option<&str>) -> String {
        let Some(child) = &terminal.dispatched_child else { return text };
        if let Some(reason) = resume_fallback {
            text.push_str(&format!("\n[subagent_resume_fallback: {reason}]"));
        }
        if !terminal.child_name.is_empty() {
            let identity = dispatch_identity(&terminal.child_name, child, &terminal.task_summary);
            text.push_str(&format!("\n\n[subagent_dispatch: {identity}]"));
        }
        text.push_str(&self.makefun_receipt(&terminal.actual_context));
        text.push_str(&format!("\n\n[subagent_id: {child}]"));
        text
    }
}

/// What fits into a tool result, the handle of the full text, and whether something is missing.
/// The limit is in bytes: it leaves room for the framing of the tool, also for multi-byte reports.
fn parent_report(store: &Store, parent: &str, text: &str) -> (String, Option<String>, bool) {
    if text.len() <= 12_000 {
        return (text.to_owned(), None, false);
    }
    let head = text.floor_char_boundary(6_000);
    let tail = text.ceil_char_boundary(text.len() - 4_000);
    let handle = store
        .put_blob(text.as_bytes(), "text/plain; charset=utf-8")
        .and_then(|blob| {
            store.issue_evidence_handle(
                parent,
                &blob.blake3,
                harness_store::EvidenceHandleMeta {
                    captured_bytes: text.len(),
                    source_tool: harness_store::SUBAGENT_REPORT_SOURCE.to_owned(),
                    ..Default::default()
                },
            )
        })
        .map_err(|error| eprintln!("could not archive full subagent report: {error}"))
        .ok();
    let hint = handle.as_ref().map_or_else(
        || "The full report could not be archived; see the child session.".to_owned(),
        |handle| format!(r#"Read omitted bytes {head}..{tail} via h.evidence_slice({{handle: "{handle}", offset: {head}, limit: 6000}}) in run_code; continue from next_offset."#),
    );
    (format!("{}\n[output_truncated: true; {hint}]\n{}", &text[..head], &text[tail..]), handle, true)
}
