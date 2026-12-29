//! Full-duplex view of the same session as the web UI, including a chunked baseline.
use super::{
    approval::{approval_command, approval_prompt, approval_resolved, reply},
    clean,
    ctrl_c::CtrlC,
    input::Input,
    live_blocks::LiveBlocks,
    messages::{full_message, run_outcome},
    one_line,
    rpc::Rpc,
    run::Output,
    settings, string,
    style::{notice, stderr_is_terminal, stdout_is_terminal, Paint},
    Error, Result,
};
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::io::Write;
#[derive(Default)]
struct View {
    output: Output,
    finalized: HashSet<String>,
    live_blocks: LiveBlocks,
    users: HashSet<String>,
    approvals: VecDeque<Value>,
    typed: Option<String>,
    /// The answer of this run as it was written on the screen.
    live_text: String,
}
impl View {
    async fn event(&mut self, rpc: &mut Rpc, sid: &str, event: &Value, baseline: bool) -> Result<()> {
        let data = &event["data"];
        let kind = event["type"].as_str().unwrap_or("");
        if matches!(kind, "input.enqueued" | "permission.requested" | "permission.resolved" | "run.finished") {
            self.output.end_line();
        }
        match kind {
            "input.enqueued" => {
                let id = string(data, "message_id");
                if self.users.insert(id) {
                    let text = clean(&full_message(rpc, sid, data).await?);
                    // On a terminal the line that the user just typed is still there.
                    let is_typed = self.typed.take_if(|typed| *typed == text).is_some();
                    match stdout_is_terminal() {
                        true if is_typed => {}
                        true => println!("\n{}", quoted(&text, Paint::stdout())),
                        false => println!("\n[user] {text}"),
                    }
                }
            }
            "run.started" => {
                self.output.run = Some(string(data, "run_id"));
                self.live_text.clear();
                if !baseline {
                    running(self.output.run.as_deref().unwrap_or(""));
                }
            }
            "run.finished" => {
                if self.output.run.as_deref() == event["run_id"].as_str().or_else(|| data["run_id"].as_str()) {
                    self.output.run = None;
                }
                if !baseline {
                    let plain =
                        format!("[run {}: {}]", one_line(&string(data, "status")), one_line(&string(data, "reason")));
                    notice(&plain, |paint| {
                        run_outcome(data).map(|text| paint.bad(&format!("✗ {text}"))).unwrap_or_default()
                    });
                }
            }
            "input.cancelled" => {
                if !baseline {
                    let reason = one_line(&string(data, "reason"));
                    notice(&format!("[input cancelled: {reason}]"), |paint| {
                        paint.dim(&format!("– Message cancelled: {reason}"))
                    });
                }
            }
            "message.finalized" if data["role"] == "assistant" => {
                let id = string(data, "message_id");
                self.live_blocks.retire(&id);
                if self.finalized.insert(id.clone()) {
                    self.thinking(&id, data);
                    let text = full_message(rpc, sid, data).await?;
                    // Each step of an answer comes once more as a message of its own.
                    let is_shown = stdout_is_terminal() && self.live_text.contains(text.trim_end());
                    if !is_shown {
                        self.output.render(&id, &text)?;
                    }
                    println!();
                    self.output.is_open = false;
                }
            }
            "tool.state" => {
                if self.output.tool(data) && !stderr_is_terminal() {
                    eprintln!("[tool: {}]", one_line(&string(data, "name")));
                }
            }
            "permission.requested" => {
                if !self.approvals.iter().any(|a| a["permission_id"] == data["permission_id"]) {
                    self.approvals.push_back(data.clone());
                    if !baseline && self.approvals.len() == 1 {
                        approval_prompt(data);
                    }
                }
            }
            "permission.resolved" => {
                let before = self.approvals.len();
                self.approvals.retain(|a| a["permission_id"] != data["permission_id"]);
                if !baseline && before != self.approvals.len() {
                    approval_resolved(data);
                    if let Some(next) = self.approvals.front() {
                        approval_prompt(next);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn thinking(&mut self, id: &str, data: &Value) {
        if (data["reasoning"].as_str().is_some_and(|s| !s.is_empty()) || data["reasoning_deferred"] == true)
            && self.output.thinking.insert(id.to_owned())
        {
            notice("[thinking]", |paint| paint.dim("  Thinking…"));
        }
    }
    fn live(&mut self, params: &Value, delta: bool) -> Result<()> {
        if params["message_id"].as_str().is_some_and(|id| self.finalized.contains(id)) {
            return Ok(());
        }
        let block = if delta { self.live_blocks.delta(params) } else { self.live_blocks.snapshot(params) };
        if let Some(block) = block {
            if !block.reasoning.is_empty() && self.output.thinking.insert(block.message_id.clone()) {
                notice("[thinking]", |paint| paint.dim("  Thinking…"));
            }
            self.output.render(&block.message_id, &block.text)?;
            self.live_text.clone_from(&block.text);
        }
        Ok(())
    }
}
fn running(run: &str) {
    notice(&format!("[running: {}]", one_line(run)), |paint| paint.dim("● Working… (Ctrl+C stops)"));
}

fn prompt() {
    if stderr_is_terminal() {
        eprint!("\n{} ", Paint::stderr().accent("›"));
    } else {
        eprint!("> ");
    }
}

/// A message of the user, with a bar at its side.
fn quoted(text: &str, paint: Paint) -> String {
    text.trim_end().lines().map(|line| format!("{} {line}", paint.accent("▌"))).collect::<Vec<_>>().join("\n") + "\n"
}

pub(super) async fn chat(rpc: &mut Rpc, input: &mut Input, sid: &str) -> Result<i32> {
    rpc.call("event.subscribe", json!({"session_ids":[sid],"include_global":false,"mode":"baseline"})).await?;
    let mut view = View::default();
    let mut baseline = true;
    let mut ctrl_c = CtrlC::listen()?;
    let mut interrupted = false;
    let mut pending_input: Option<String> = None;
    let greeting = "Loading history; live changes from every client will follow. /help for commands, /exit quits.";
    notice(greeting, |paint| {
        paint.dim("This session is shared with every client. /help lists the commands, /exit leaves.")
    });
    loop {
        tokio::select! {
            biased;
            () = ctrl_c.pressed() => {
                if interrupted { return Err(Error::interrupted()); }
                interrupted=true;
                if let Some(run)=&view.output.run {
                    tokio::select! {
                        result=rpc.mutate("turn.interrupt",json!({"session_id":sid,"run_id":run})) => { result?; },
                        () = ctrl_c.pressed() => return Err(Error::interrupted()),
                    }
                    eprintln!("Stopping turn; Ctrl+C again exits.");
                } else { eprintln!("Ctrl+C again exits (queued input will be stopped when it starts)."); }
            }
            notification=rpc.events.recv() => {
                let Some(notification) = notification else {
                    eprintln!("Session disconnected; reconnecting...");
                    *rpc = rpc.endpoint().reconnect(async |replacement| {
                        replacement.start_subscription(sid, None).await?;
                        Ok(replacement)
                    }).await?;
                    baseline = true;
                    view.live_blocks = LiveBlocks::default();
                    view.approvals.clear();
                    view.output.run = None;
                    continue;
                };
                let params=&notification["params"];
                match notification["method"].as_str().unwrap_or("") {
                    "subscription.snapshot" => {
                        for event in params["timeline"].as_array().into_iter().flatten() {
                            view.event(rpc,sid,event,true).await?;
                            if let Some(wanted) = &pending_input {
                                let data = &event["data"];
                                if (event["type"] == "run.started" && data["input_ids"].as_array().is_some_and(|ids| ids.iter().any(|id| id == wanted)))
                                    || (matches!(event["type"].as_str(), Some("input.delivered" | "input.cancelled" | "input.uncertain" | "input.rejected")) && data["input_id"] == *wanted) {
                                    pending_input = None;
                                }
                            }
                        }
                        for block in params["live_blocks"].as_array().into_iter().flatten() { view.live(block, false)?; }
                    }
                    "subscription.synced" => {
                        baseline=false;
                        if let Some(run)=&view.output.run {running(run);}
                        if let Some(approval)=view.approvals.front(){approval_prompt(approval);} else {prompt();}
                    }
                    "event" if params["stream_id"]==sid => {
                        view.event(rpc,sid,params,baseline).await?;
                        if params["type"]=="run.started" {
                            if let Some(wanted)=&pending_input {
                                if params["data"]["input_ids"].as_array().is_some_and(|ids|ids.iter().any(|id|id==wanted)) {
                                    pending_input=None;
                                    if interrupted {rpc.mutate("turn.interrupt",json!({"session_id":sid,"run_id":view.output.run})).await?;}
                                }
                            }
                        }
                        if pending_input.as_deref() == params["data"]["input_id"].as_str() {
                            match params["type"].as_str() {
                                Some("input.delivered") => {
                                    pending_input = None;
                                    if interrupted { rpc.mutate("turn.interrupt", json!({"session_id":sid,"run_id":params["data"]["run_id"]})).await?; }
                                }
                                Some("input.cancelled" | "input.uncertain") => pending_input = None,
                                _ => {}
                            }
                        }
                        if params["type"]=="run.finished" {prompt();}
                    }
                    "stream.snapshot" if params["session_id"]==sid => {view.live(params, false)?;}
                    "stream.delta" if params["session_id"]==sid => {view.live(params, true)?;}
                    "server.warning" => eprintln!("Server warning received; inspect daemon logs."),
                    _=>{}
                }
                std::io::stderr().flush()?;
            }
            line=input.recv(), if !baseline && (!view.approvals.is_empty() || view.output.run.is_none() && pending_input.is_none()) => {
                let Some(line)=line else {
                    // EOF must never leave our submitted run waiting for approval.
                    while let Some(approval)=view.approvals.pop_front(){reply(rpc,&approval,"reject").await?;}
                    return Ok(0);
                };
                if line.trim()=="/exit" {return Ok(0);}
                if let Some(answer)=approval_command(&line) {
                    if let (Some(approval), Some(choice))=(view.approvals.front(), answer) {
                        match reply(rpc,approval,choice).await {
                            Ok(_)=>{view.approvals.pop_front();if let Some(next)=view.approvals.front(){approval_prompt(next);}},
                            Err(error)=>eprintln!("Approval not accepted: {}",error),
                        }
                    } else if view.approvals.is_empty() {
                        eprintln!("No pending approval; answer ignored.");
                    } else {eprintln!("Use /approve once, /approve always or /approve reject.");}
                } else if !view.approvals.is_empty() {
                    eprintln!("Approval pending; use /approve once, /approve always or /approve reject.");
                } else if let Some(cmd) = parse_local_command(&line) {
                    handle_local_command(rpc, cmd).await;
                    prompt();
                    std::io::stderr().flush()?;
                } else if !line.trim().is_empty() {
                    view.typed=Some(clean(&line));
                    interrupted=false;
                    let summary=rpc.call("session.get",json!({"session_id":sid})).await?;
                    let accepted=rpc.mutate("turn.send",json!({"session_id":sid,"expected_seq":summary["view_revision"],"content":[{"type":"text","text":line}],"delivery":"queue"})).await?;
                    pending_input=Some(string(&accepted,"input_id"));
                }
            }
        }
    }
}

enum LocalCommand<'a> {
    Help,
    Settings(Option<&'a str>),
}

fn parse_local_command(line: &str) -> Option<LocalCommand<'_>> {
    let trimmed = line.trim();
    if trimmed == "/help" {
        return Some(LocalCommand::Help);
    }
    if trimmed == "/settings" {
        return Some(LocalCommand::Settings(None));
    }
    if let Some(rest) = trimmed.strip_prefix("/settings ") {
        let arg = rest.trim();
        return Some(LocalCommand::Settings(if arg.is_empty() { None } else { Some(arg) }));
    }
    None
}

async fn handle_local_command(rpc: &mut Rpc, cmd: LocalCommand<'_>) {
    match cmd {
        LocalCommand::Help => {
            println!("Chat commands:");
            println!("  /help                 Show this help");
            println!("  /settings [section]   Show read-only settings ({})", settings::section_names());
            println!("  /exit                 Quit chat");
            println!("  /approve <choice>     Approve once / always / reject when prompted");
            println!("  Ctrl+C                Stop current turn; press again to exit");
        }
        LocalCommand::Settings(raw) => {
            let section = match raw {
                None => settings::SettingsSection::All,
                Some(name) => match settings::SettingsSection::parse(name) {
                    Some(sec) => sec,
                    None => {
                        eprintln!(
                            "Unknown settings section '{}'. Available: {}",
                            clean(name),
                            settings::section_names()
                        );
                        return;
                    }
                },
            };
            let snap = settings::fetch(rpc, section).await;
            print!("{}", settings::for_terminal(&snap.to_text(section)));
        }
    }
}
