//! `harness run`: one prompt, followed until its run has ended.

use super::{
    approval::{approval_command, approval_prompt, approval_resolved},
    clean,
    ctrl_c::CtrlC,
    endpoint::RunEndpoint,
    input::Input,
    live_blocks::LiveBlocks,
    messages::{full_message_of_run, run_outcome, tool_detail},
    one_line,
    rpc::Rpc,
    string,
    style::{notice, stderr_is_terminal, stdout_is_terminal, terminal_width, Paint},
    text::fit,
    wake::WakeWatch,
    Error, Result,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;

#[derive(Default)]
pub(super) struct Output {
    wake: WakeWatch,
    pub(super) run: Option<String>,
    rendered: HashMap<String, String>,
    pub(super) thinking: HashSet<String>,
    pub(super) tools: HashSet<String>,
    last_reply: String,
    denied: bool,
    stopped: bool,
    terminal: Option<i32>,
    /// The text on the last line goes on.
    pub(super) is_open: bool,
}
impl Output {
    /// Begins a new line for a notice when a terminal shows it below unfinished text.
    pub(super) fn end_line(&mut self) {
        if std::mem::take(&mut self.is_open) && stderr_is_terminal() {
            eprintln!();
        }
    }

    /// Says on a terminal which tool works, and later when it failed. Returns whether the tool is a new one.
    pub(super) fn tool(&mut self, data: &Value) -> bool {
        let call = string(data, "call_id");
        self.end_line();
        let is_new = self.tools.insert(call.clone());
        let name = one_line(&string(data, "name"));
        if stderr_is_terminal() {
            let paint = Paint::stderr();
            if is_new {
                let detail = tool_detail(data).unwrap_or_default();
                eprintln!("{}", paint.dim(fit(&format!("  • {name}  {detail}"), terminal_width() - 1).trim_end()));
            }
            if data["state"] == "failed" && self.tools.insert(format!("{call} failed")) {
                let error = string(data, "error");
                let error = one_line(error.trim().lines().next().unwrap_or(""));
                eprintln!("{}", paint.bad(fit(&format!("  ✗ {name}  {error}"), terminal_width() - 1).trim_end()));
            }
        }
        is_new
    }

    pub(super) fn render(&mut self, id: &str, text: &str) -> Result<()> {
        let old = self.rendered.entry(id.to_owned()).or_default();
        if let Some(suffix) = text.strip_prefix(old.as_str()) {
            print!("{}", clean(suffix));
        } else if text != old {
            print!("\n{}", clean(text));
        }
        if text != old {
            self.is_open = !text.ends_with('\n');
        }
        *old = text.to_owned();
        std::io::stdout().flush()?;
        Ok(())
    }
}

async fn next_run_event(rpc: &mut Rpc, timeline: &mut VecDeque<Value>) -> Option<Value> {
    loop {
        if let Some(event) = timeline.pop_front() {
            return Some(event);
        }
        let mut event = rpc.events.recv().await?;
        if event["method"] == "subscription.snapshot" {
            if let Value::Array(events) = event["params"]["timeline"].take() {
                timeline
                    .extend(events.into_iter().map(|event| json!({"jsonrpc":"2.0","method":"event","params":event})));
            }
            if let Value::Array(blocks) = event["params"]["live_blocks"].take() {
                timeline.extend(
                    blocks.into_iter().map(|block| json!({"jsonrpc":"2.0","method":"stream.snapshot","params":block})),
                );
            }
        } else {
            return Some(event);
        }
    }
}

pub(super) async fn turn(
    rpc: &mut Rpc,
    input: &mut Input,
    sid: &str,
    prompt: String,
    json_output: bool,
    no_stream: bool,
    endpoint: RunEndpoint<'_>,
) -> Result<i32> {
    let mut ctrl_c = CtrlC::listen()?;
    let (mut cursor, mut live_blocks) = rpc.subscribe(sid).await?;
    let mut written_live_revs = HashMap::new();
    let mut timeline = VecDeque::new();
    let summary = endpoint.call(rpc, "session.get", json!({"session_id":sid})).await?;
    let accepted = endpoint.mutate(rpc, "turn.send", json!({"session_id":sid,"expected_seq":summary["view_revision"],"content":[{"type":"text","text":prompt}],"delivery":"queue"})).await?;
    let input_id = accepted["input_id"].as_str().ok_or_else(|| Error::client("No input_id in acceptance"))?.to_owned();
    let mut output = Output::default();
    let mut approvals: VecDeque<Value> = VecDeque::new();
    loop {
        tokio::select! {
            biased;
            () = ctrl_c.pressed() => {
                // Once the run has ended only its background work is left, which the server goes on with.
                if output.stopped || output.terminal.is_some() { return Err(Error::interrupted()); }
                output.stopped = true;
                approvals.clear();
                if let Some(run) = &output.run {
                    endpoint.mutate(rpc, "turn.interrupt", json!({"session_id":sid,"run_id":run})).await?;
                    eprintln!("Stopping turn; Ctrl+C again exits.");
                } else { eprintln!("Stopping as soon as the queued turn starts; Ctrl+C again exits."); }
            }
            _ = tokio::time::sleep_until(output.wake.deadline.unwrap_or_else(tokio::time::Instant::now)), if output.wake.deadline.is_some() => break,
            line = input.lines.recv(), if !input.eof && !approvals.is_empty() => {
                let Some(line) = line else {
                    input.eof = true;
                    // EOF cannot leave a script hanging on an approval.
                    while let Some(approval) = approvals.pop_front() { output.denied |= endpoint.reply(rpc, &approval, "reject").await?; }
                    continue;
                };
                if let Some(approval) = approvals.front() {
                    if let Some(Some(decision)) = approval_command(&line) {
                        output.denied |= endpoint.reply(rpc, approval, decision).await?;
                        approvals.pop_front();
                        if let Some(next) = approvals.front() { approval_prompt(next); }
                    } else { eprintln!("Use /approve once, /approve always or /approve reject."); }
                }
            }
            event = next_run_event(rpc, &mut timeline) => {
                let Some(event) = event else {
                    Box::pin(endpoint.resubscribe(rpc, sid, &mut cursor)).await?;
                    live_blocks = LiveBlocks::default();
                    continue;
                };
                let method = string(&event,"method");
                let params = &event["params"];
                if matches!(method.as_str(), "event" | "subscription.synced" | "subscription.watermark") {
                    if let Some(gseq) = params["gseq"].as_str() {
                        let seq = gseq.parse::<u64>().map_err(|_| Error::client("Invalid event sequence"))?;
                        let seen = cursor.gseq.parse::<u64>().map_err(|_| Error::client("Invalid subscription cursor"))?;
                        if method == "event" && seq <= seen { continue; }
                        if seq > seen { cursor.gseq = gseq.to_owned(); }
                    }
                }
                if method == "event" && params["stream_id"] == sid {
                    let kind = string(params,"type"); let data = &params["data"];
                    if kind == "message.finalized" {
                        if let Some(id) = data["message_id"].as_str() {
                            live_blocks.retire(id);
                            written_live_revs.remove(id);
                        }
                    }
                    if (kind == "run.started" && data["input_ids"].as_array().is_some_and(|ids|ids.iter().any(|id|id == &input_id)))
                        || (kind == "input.delivered" && data["input_id"] == input_id) {
                        output.run = Some(string(data,"run_id"));
                        if output.stopped { endpoint.mutate(rpc, "turn.interrupt", json!({"session_id":sid,"run_id":output.run})).await?; }
                    }
                    if kind == "input.rejected" && data["input_id"] == input_id { return Err(Error::client(format!("Input rejected: {}", one_line(&string(data,"reason"))))); }
                    if kind == "input.cancelled" && data["input_id"] == input_id { return Ok(130); }
                    if kind == "input.uncertain" && data["input_id"] == input_id { return Err(Error::client("Input delivery was not confirmed; it was not retried")); }
                    if kind == "run.started" && output.run.as_deref() != data["run_id"].as_str() {
                        if output.wake.continues(&data["input_ids"]) {
                            // The server's automatic continuation: follow it as the same task.
                            output.run = Some(string(data,"run_id"));
                            output.wake.resumed(&data["input_ids"]);
                            output.terminal = None;
                        } else if output.run.is_some() {
                            output.wake.started.push((string(data,"run_id"), data["input_ids"].clone()));
                        }
                    }
                    if output.run.is_none() { continue; }
                    if let Some(run) = &output.run { output.wake.note_work(&kind, data, run, tokio::time::Instant::now()); }
                    // Durable events carry run_id at the top level; permission events do not.
                    if let Some(run) = params["run_id"].as_str().or_else(||data["run_id"].as_str()) { if Some(run) != output.run.as_deref() { continue; } }
                    if json_output { println!("{event}"); std::io::stdout().flush()?; }
                    output.wake.note(&kind);
                    if output.wake.settled(&kind, tokio::time::Instant::now()) { break; }
                    match kind.as_str() {
                        "tool.state" if !json_output => {
                            output.tool(data);
                        }
                        "permission.requested" => {
                            if input.eof || output.stopped { output.denied |= endpoint.reply(rpc, data, "reject").await?; }
                            else { if approvals.is_empty() { approval_prompt(data); } approvals.push_back(data.clone()); }
                        }
                        "permission.resolved" => {
                            output.denied |= matches!(data["decision"].as_str(), Some("reject" | "timeout"));
                            let before = approvals.len();
                            approvals.retain(|a| a["permission_id"] != data["permission_id"]);
                            if before != approvals.len() {
                                approval_resolved(data);
                                if let Some(next) = approvals.front() { approval_prompt(next); }
                            }
                        }
                        "message.finalized" if !json_output && data["role"] == "assistant" => {
                            output.last_reply = full_message_of_run(&endpoint, rpc, sid, data).await?;
                        }
                        "run.finished" => {
                            let code = run_exit_code(data, output.stopped, output.denied);
                            output.terminal = Some(code);
                            if code == 4 {
                                eprintln!("Run paused for quota recovery; a resume is scheduled. Do not resubmit the task.");
                            } else if data["status"] != "succeeded" {
                                let plain = format!("Run {}: {}", one_line(&string(data, "status")), one_line(&string(data, "reason")));
                                notice(&plain, |paint| paint.bad(&run_outcome(data).unwrap_or_else(|| plain.clone())));
                            }
                            output.wake.note_finish(data);
                            if !output.wake.finished(code == 0, tokio::time::Instant::now()) { break; }
                            if let Some((run, inputs)) = output.wake.already_continued() {
                                output.run = Some(run);
                                output.wake.resumed(&inputs);
                                output.terminal = None;
                            } else if output.wake.waits_for_work() {
                                eprintln!("Waiting for work in the background; Ctrl+C leaves it running.");
                            }
                        }
                        "error" if data["terminal"] == true => return Err(Error::client("Terminal server error")),
                        _ => {}
                    }
                } else if matches!(method.as_str(), "stream.snapshot" | "stream.delta") && params["session_id"] == sid {
                    if !json_output || no_stream { continue; }
                    let is_delta = method == "stream.delta";
                    let block = if is_delta { live_blocks.delta(params) } else { live_blocks.snapshot(params) };
                    let Some(block) = block else { continue; };
                    if output.run.is_none() { continue; }
                    if is_delta && written_live_revs.get(&block.message_id).map(String::as_str) != params["base_rev"].as_str() {
                        // An initial live block may have been filtered before our run started.
                        println!("{}", json!({"jsonrpc":"2.0","method":"stream.snapshot","params":block}));
                    } else {
                        println!("{event}");
                    }
                    written_live_revs.insert(block.message_id.clone(), block.rev.clone());
                    std::io::stdout().flush()?;
                } else if method == "server.warning" { eprintln!("Server warning received; inspect daemon logs."); }
            }
        }
    }
    if !json_output {
        println!(
            "{}",
            if stdout_is_terminal() { format!("\n{}", clean(&output.last_reply)) } else { output.last_reply }
        );
    }
    Ok(output.terminal.unwrap_or(1))
}
fn run_exit_code(data: &Value, stopped: bool, denied: bool) -> i32 {
    if stopped {
        return 130;
    }
    if !denied
        && matches!(data["status"].as_str(), Some("succeeded" | "cancelled"))
        && data["reason"] == harness_runtime::actor::RUN_FINISHED_REASON_QUOTA_PAUSED
    {
        return 4;
    }
    if data["status"] == "cancelled" {
        return 130;
    }
    if denied {
        return 3;
    }
    if data["status"] == "succeeded" {
        0
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_exit_code_differentiates_scheduled_wrap_from_a_completed_task() {
        let wrap = json!({"status":"succeeded", "reason":"quota_paused"});
        assert_eq!(run_exit_code(&wrap, false, false), 4);
        assert_eq!(run_exit_code(&wrap, false, true), 3);
        assert_eq!(run_exit_code(&wrap, true, false), 130);
        assert_eq!(run_exit_code(&json!({"status":"cancelled","reason":"quota_paused"}), false, false), 4);
        assert_eq!(run_exit_code(&json!({"status":"cancelled","reason":"user_steered"}), false, false), 130);
        assert_eq!(run_exit_code(&json!({"status":"failed","reason":"quota_paused"}), false, false), 1);
        assert_eq!(run_exit_code(&json!({"status":"succeeded","reason":"succeeded"}), false, false), 0);
        assert_eq!(run_exit_code(&json!({"status":"succeeded","reason":"batch_boundary"}), false, false), 0);
    }
}
