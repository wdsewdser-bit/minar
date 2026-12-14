//! Full-duplex view of the same session as the web UI, including a chunked baseline.
use super::*;
#[derive(Default)]
struct View {
    output: Output,
    finalized: HashSet<String>,
    live_blocks: LiveBlocks,
    users: HashSet<String>,
    approvals: VecDeque<Value>,
}
impl View {
    async fn event(
        &mut self,
        rpc: &mut Rpc,
        sid: &str,
        event: &Value,
        baseline: bool,
    ) -> Result<()> {
        let data = &event["data"];
        match event["type"].as_str().unwrap_or("") {
            "input.enqueued" => {
                let id = string(data, "message_id");
                if self.users.insert(id) {
                    println!("\n[user] {}", clean(&full_message(rpc, sid, data).await?));
                }
            }
            "run.started" => {
                self.output.run = Some(string(data, "run_id"));
                if !baseline {
                    eprintln!(
                        "[running: {}]",
                        one_line(self.output.run.as_deref().unwrap_or(""))
                    );
                }
            }
            "run.finished" => {
                if self.output.run.as_deref()
                    == event["run_id"].as_str().or_else(|| data["run_id"].as_str())
                {
                    self.output.run = None;
                }
                if !baseline {
                    eprintln!(
                        "[run {}: {}]",
                        one_line(&string(data, "status")),
                        one_line(&string(data, "reason"))
                    );
                }
            }
            "input.cancelled" => {
                if !baseline {
                    eprintln!("[input cancelled: {}]", one_line(&string(data, "reason")));
                }
            }
            "message.finalized" if data["role"] == "assistant" => {
                let id = string(data, "message_id");
                self.live_blocks.retire(&id);
                if self.finalized.insert(id.clone()) {
                    self.thinking(&id, data);
                    self.output
                        .render(&id, &full_message(rpc, sid, data).await?)?;
                    println!();
                }
            }
            "tool.state" => {
                if self.output.tools.insert(string(data, "call_id")) {
                    eprintln!("[tool: {}]", one_line(&string(data, "name")));
                }
            }
            "permission.requested" => {
                if !self
                    .approvals
                    .iter()
                    .any(|a| a["permission_id"] == data["permission_id"])
                {
                    self.approvals.push_back(data.clone());
                    if !baseline && self.approvals.len() == 1 {
                        approval_prompt(data);
                    }
                }
            }
            "permission.resolved" => {
                let before = self.approvals.len();
                self.approvals
                    .retain(|a| a["permission_id"] != data["permission_id"]);
                if !baseline && before != self.approvals.len() {
                    eprintln!(
                        "[approval resolved: {} ({})]",
                        one_line(&string(data, "permission_id")),
                        one_line(&string(data, "decision"))
                    );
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
        if (data["reasoning"].as_str().is_some_and(|s| !s.is_empty())
            || data["reasoning_deferred"] == true)
            && self.output.thinking.insert(id.to_owned())
        {
            eprintln!("[thinking]");
        }
    }
    fn live(&mut self, params: &Value, delta: bool) -> Result<()> {
        if params["message_id"].as_str().is_some_and(|id| self.finalized.contains(id)) {
            return Ok(());
        }
        let block = if delta { self.live_blocks.delta(params) } else { self.live_blocks.snapshot(params) };
        if let Some(block) = block {
            if !block.reasoning.is_empty() && self.output.thinking.insert(block.message_id.clone()) {
                eprintln!("[thinking]");
            }
            self.output.render(&block.message_id, &block.text)?;
        }
        Ok(())
    }
}
pub(super) async fn chat(rpc: &mut Rpc, input: &mut Input, sid: &str) -> Result<i32> {
    rpc.call(
        "event.subscribe",
        json!({"session_ids":[sid],"include_global":false,"mode":"baseline"}),
    )
    .await?;
    let mut view = View::default();
    let mut baseline = true;
    let mut interrupted = false;
    let mut pending_input: Option<String> = None;
    eprintln!("Loading history; live changes from every client will follow. /help for commands, /exit quits.");
    loop {
        tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => {
                if interrupted { return Err(Error::interrupted()); }
                interrupted=true;
                if let Some(run)=&view.output.run {
                    tokio::select! {
                        result=rpc.mutate("turn.interrupt",json!({"session_id":sid,"run_id":run})) => { result?; },
                        _=tokio::signal::ctrl_c() => return Err(Error::interrupted()),
                    }
                    eprintln!("Stopping turn; Ctrl+C again exits.");
                } else { eprintln!("Ctrl+C again exits (queued input will be stopped when it starts)."); }
            }
            notification=rpc.events.recv() => {
                let Some(notification) = notification else {
                    eprintln!("Session disconnected; reconnecting...");
                    *rpc = rpc.endpoint().reconnect(async |mut replacement| {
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
                        if let Some(run)=&view.output.run {eprintln!("[running: {}]",one_line(run));}
                        if let Some(approval)=view.approvals.front(){approval_prompt(approval);} else {eprint!("> ");}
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
                        if params["type"]=="run.finished" {eprint!("> ");}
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
                    eprint!("> ");
                    std::io::stderr().flush()?;
                } else if !line.trim().is_empty() {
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
            println!("  /settings [section]   Show read-only settings ({})", settings::SECTION_NAMES.join(", "));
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
                            settings::SECTION_NAMES.join(", ")
                        );
                        return;
                    }
                },
            };
            let snap = settings::fetch(rpc, section).await;
            print!("{}", snap.to_text(section));
        }
    }
}
