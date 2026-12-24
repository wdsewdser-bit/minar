//! Thin terminal client. No provider, store or runtime is instantiated here.
mod auth;
mod bootstrap;
mod chat;
mod rpc;
pub mod settings;
pub mod tui;
use chat::chat;
use harness_server::replay::Cursor;
use harness_types::events::{LiveBlock, LiveBlockDelta, LiveFieldChange};
use rpc::Rpc;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    io::{BufRead, Write},
    path::PathBuf,
    time::Duration,
};
use tokio::sync::mpsc;
type Result<T> = std::result::Result<T, Error>;
#[derive(Debug)]
pub struct Error {
    code: i32,
    message: String,
    kind: ErrorKind,
}
#[derive(Debug, PartialEq, Eq)]
enum ErrorKind {
    Other,
    Transport,
    Rpc(i64),
}
impl Error {
    fn transport(message: &str) -> Self {
        Self {
            kind: ErrorKind::Transport,
            ..Self::client(message)
        }
    }
    fn client(message: impl Into<String>) -> Self {
        Self {
            code: 1,
            message: message.into(),
            kind: ErrorKind::Other,
        }
    }
    fn usage(message: impl Into<String>) -> Self {
        Self {
            code: 2,
            message: message.into(),
            kind: ErrorKind::Other,
        }
    }
    fn interrupted() -> Self {
        Self {
            code: 130,
            message: "Interrupted".into(),
            kind: ErrorKind::Other,
        }
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::client(e.to_string())
    }
}
const USAGE: &str = "Harness CLI
  harness ops list | clean [--keep N] [--yes] | rollback COMMIT
  harness [tui] [--session ID | --new [--cwd DIR]] [--url URL]
  harness serve [server options]
  harness backup verify --snapshot-db FILE --session-id ID  (offline; no restore)
  harness chat [--session ID | --new [--cwd DIR]] [--url URL]
  harness run \"prompt\" [--session ID] [--json [--no-stream]] [--url URL]
  harness sessions [--url URL]
  harness session create [--cwd DIR] [--title TITLE] [--features k=v] [--features-json JSON] [--tier TIER] [--effort EFFORT] [--policy POLICY] [--no-auto-tier] [--json] [--url URL] [--no-autostart]
  harness session set <ID> [--title TITLE] [--tier TIER] [--effort EFFORT] [--policy POLICY] [--no-auto-tier] [--features k=v] [--features-json JSON] [--json] [--url URL] [--no-autostart]
  harness session get <ID> [--json] [--url URL] [--no-autostart]
  harness settings [SECTION] [--json] [--url URL] [--no-autostart]
    Sections: features, tiers, decision, providers, mcp, devices, usage, appearance
  harness cache-keepalive [JSON_PATCH] [--url URL] [--no-autostart]
  harness chatgpt login [--device] [--url URL] [--no-autostart]
  harness chatgpt status|import|logout [--url URL]
  harness help [COMMAND] | <COMMAND> --help
  harness --version | -V

URL: --url > HARNESS_URL > http://127.0.0.1:8787
Auth: automatic local login; remote addresses require a pairing code.
Local serve starts automatically when absent; --no-autostart disables this.
Home: HARNESS_HOME or ~/.harness; default port: HARNESS_PORT or 8787
Approval: /approve once | always | reject (or /approve 1 | 2 | 3). EOF rejects.
Ctrl+C: stop current turn; again exits. /help and /settings in chat; /exit leaves chat.
Exit: 0 success, 1 failure, 2 usage, 3 permission denied, 4 quota paused (resume scheduled), 130 interrupted.";
#[derive(Debug)]
struct Options {
    command: String,
    device: bool,
    prompt: Option<String>,
    target_id: Option<String>,
    session: Option<String>,
    new: bool,
    cwd: Option<PathBuf>,
    title: Option<String>,
    tier: Option<String>,
    effort: Option<String>,
    policy: Option<String>,
    no_auto_tier: bool,
    features: Vec<String>,
    features_json: Option<String>,
    json: bool,
    no_stream: bool,
    no_autostart: bool,
    url: String,
}
impl Options {
    fn parse(command: Option<String>, args: Vec<String>) -> Result<Self> {
        let command = command.unwrap_or_else(|| "tui".into());
        if !matches!(command.as_str(), "tui" | "chat" | "run" | "sessions" | "session" | "settings" | "chatgpt" | "cache-keepalive") {
            return Err(Error::usage(USAGE));
        }
        let mut options = Self {
            command,
            device: false,
            prompt: None,
            target_id: None,
            session: None,
            new: false,
            cwd: None,
            title: None,
            tier: None,
            effort: None,
            policy: None,
            no_auto_tier: false,
            features: Vec::new(),
            features_json: None,
            json: false,
            no_stream: false,
            no_autostart: false,
            url: std::env::var("HARNESS_URL")
                .unwrap_or(crate::paths::default_url().map_err(Error::usage)?),
        };
        let mut args = args.into_iter();
        let mut seen = HashSet::new();
        let mut positional = false;
        while let Some(arg) = args.next() {
            if !positional && arg == "--" {
                positional = true;
                continue;
            }
            if !positional && arg.starts_with("--") {
                if arg != "--features" && !seen.insert(arg.clone()) {
                    return Err(Error::usage("Duplicate option"));
                }
                match arg.as_str() {
                    "--device" if options.command == "chatgpt" => options.device = true,
                    "--new" if matches!(options.command.as_str(), "chat" | "tui") => {
                        options.new = true
                    }
                    "--json" if matches!(options.command.as_str(), "run" | "session" | "settings") => options.json = true,
                    "--no-stream" if options.command == "run" => options.no_stream = true,
                    "--no-autostart" => options.no_autostart = true,
                    "--no-auto-tier" if options.command == "session" => options.no_auto_tier = true,
                    "--url" | "--session" | "--cwd" | "--title" | "--tier" | "--effort" | "--policy" | "--features" | "--features-json" => {
                        let value = args
                            .next()
                            .filter(|v| !v.is_empty() && !v.starts_with("--"))
                            .ok_or_else(|| Error::usage("Missing option value"))?;
                        match arg.as_str() {
                            "--url" => options.url = value,
                            "--session" if matches!(options.command.as_str(),"tui"|"chat"|"run"|"session") => {
                                options.session = Some(value)
                            }
                            "--cwd" if matches!(options.command.as_str(), "chat" | "tui" | "session") => {
                                options.cwd = Some(value.into())
                            }
                            "--title" if options.command == "session" => options.title = Some(value),
                            "--tier" if options.command == "session" => options.tier = Some(value),
                            "--effort" if options.command == "session" => options.effort = Some(value),
                            "--policy" if options.command == "session" => options.policy = Some(value),
                            "--features" if options.command == "session" => options.features.push(value),
                            "--features-json" if options.command == "session" => options.features_json = Some(value),
                            _ => return Err(Error::usage("Option not supported for this command")),
                        }
                    }
                    _ => return Err(Error::usage("Unknown option; use harness --help")),
                }
            } else if matches!(options.command.as_str(),"run"|"chatgpt"|"cache-keepalive"|"session"|"settings") && options.prompt.is_none() {
                options.prompt = Some(arg);
            } else if options.command == "session" && options.target_id.is_none() {
                options.target_id = Some(arg);
            } else {
                return Err(Error::usage("Unexpected argument"));
            }
        }
        if options.no_stream && !options.json {
            return Err(Error::usage("--no-stream requires --json"));
        }
        if options.command == "run" && options.prompt.as_ref().is_none_or(|p| p.trim().is_empty()) {
            return Err(Error::usage("run requires a nonempty prompt"));
        }
        if options.session.is_some() && options.new || (options.cwd.is_some() && options.command != "session" && !options.new) {
            return Err(Error::usage("Use --session ID or --new [--cwd DIR]"));
        }
        if options.command == "settings" {
            if let Some(sec) = options.prompt.as_deref() {
                if settings::SettingsSection::parse(sec).is_none() {
                    return Err(Error::usage(format!(
                        "Unknown settings section '{}'. Available: {}",
                        clean(sec),
                        settings::SECTION_NAMES.join(", ")
                    )));
                }
            }
        }
        if options.command == "chatgpt" && !matches!(options.prompt.as_deref(),Some("login"|"status"|"import"|"logout")) {return Err(Error::usage("Use harness chatgpt login [--device] | status | import | logout"));}
        if options.command == "session" {
            let sub = options.prompt.as_deref().ok_or_else(|| Error::usage("Use harness session create|set|get"))?;
            match sub {
                "create" => {
                    if options.session.is_some() || options.target_id.is_some() {
                        return Err(Error::usage("session create does not take a session ID"));
                    }
                }
                "set" | "get" => {
                    if options.cwd.is_some() {
                        return Err(Error::usage("--cwd is only supported for session create"));
                    }
                    if options.session.is_some() && options.target_id.is_some() {
                        return Err(Error::usage("Pass session ID once (positional or --session)"));
                    }
                    if options.session.is_none() && options.target_id.is_none() {
                        return Err(Error::usage("session set|get requires a session ID"));
                    }
                    if sub == "get" && (options.title.is_some() || options.tier.is_some() || options.effort.is_some() || options.policy.is_some() || options.no_auto_tier || !options.features.is_empty() || options.features_json.is_some()) {
                        return Err(Error::usage("session get does not accept update flags"));
                    }
                }
                _ => return Err(Error::usage("Use harness session create|set|get")),
            }
        }
        options.url = auth::normalize_url(&options.url)?;
        Ok(options)
    }
}
/// Detached OS reader: unlike tokio stdin, it does not prevent Ctrl+C shutdown on a blocked read.
struct Input {
    lines: mpsc::Receiver<String>,
    eof: bool,
    auth_reader: Option<mpsc::Sender<String>>,
}
impl Input {
    fn start() -> Self {
        let (tx, lines) = mpsc::channel(64);
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                if tx.blocking_send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            lines,
            eof: false,
            auth_reader: None,
        }
    }
    fn auth_only() -> Self {
        let (sender, lines) = mpsc::channel(1);
        Self {
            lines,
            eof: false,
            auth_reader: Some(sender),
        }
    }
    async fn recv(&mut self) -> Option<String> {
        if let Some(sender) = self.auth_reader.take() {
            std::thread::spawn(move || {
                let mut line = String::new();
                if std::io::stdin()
                    .read_line(&mut line)
                    .ok()
                    .is_some_and(|n| n > 0)
                {
                    let _ = sender.blocking_send(line);
                }
            });
        }
        let line = self.lines.recv().await;
        self.eof |= line.is_none();
        line
    }
}
pub async fn entry(command: Option<String>, args: Vec<String>) -> i32 {
    // Git Bash / script launchers may propagate the Windows ignore-Ctrl+C flag.
    // Clear only that inherited flag; Tokio owns the actual console handler.
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 0);
    }
    if command
        .as_deref()
        .is_some_and(|s| matches!(s, "--version" | "-V"))
    {
        println!("harness {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    if command
        .as_deref()
        .is_some_and(|s| matches!(s, "--help" | "-h" | "help"))
        || args.iter().any(|s| s == "--help" || s == "-h")
    {
        println!("{USAGE}");
        return 0;
    }
    let result = async {
        let options = Options::parse(command, args)?;
        let mut input = if options.command == "tui" {
            Input::auth_only()
        } else {
            Input::start()
        };
        bootstrap::ensure_server(&options.url, options.no_autostart).await?;
        let mut token = auth::credential(&options.url, &mut input, false).await?;
        let mut rpc = match Rpc::connect(&options.url, &token).await {
            Ok(rpc) => rpc,
            Err(error)
                if auth::is_loopback(&options.url) && error.message == "LOCAL_AUTH_REQUIRED" =>
            {
                token = auth::credential(&options.url, &mut input, true).await?;
                Rpc::connect(&options.url, &token).await?
            }
            Err(error) if error.message == "LOCAL_AUTH_REQUIRED" => {
                return Err(Error::client(
                    "Saved remote token is invalid; move its credential file aside and pair again",
                ))
            }
            Err(error) => return Err(error),
        };
        if options.command == "tui" {
            return Box::pin(tui::terminal(rpc, options.session, options.new, options.cwd)).await;
        }
        Box::pin(execute(options, &token, &mut rpc, &mut input)).await
    }
    .await;
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("harness: {}", clean(&error.message));
            error.code
        }
    }
}
fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}
fn one_line(text: &str) -> String {
    clean(text).split_whitespace().collect::<Vec<_>>().join(" ")
}
fn string(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or("").to_owned()
}
async fn execute(options: Options, token: &str, rpc: &mut Rpc, input: &mut Input) -> Result<i32> {
    if options.command=="cache-keepalive" {
        let value=if let Some(raw)=options.prompt {
            let config:Value=serde_json::from_str(&raw).map_err(|_|Error::usage("cache-keepalive expects a JSON settings patch"))?;
            rpc.call("cache.keepalive.set",json!({"config":config})).await?
        } else {rpc.call("cache.keepalive.get",json!({})).await?};
        println!("{}",serde_json::to_string_pretty(&value).map_err(|e|Error::client(e.to_string()))?);return Ok(0);
    }
    if options.command == "chatgpt" {
        let action=options.prompt.as_deref().unwrap_or("status");
        if action != "login" {
            let result=rpc.call(&format!("chatgpt.{action}"),json!({})).await?;
            println!("{}",result);return Ok(0);
        }
        let device=options.device || !auth::is_loopback(&options.url);
        let result=rpc.call("chatgpt.login",json!({"method":if device{"device"}else{"browser"}})).await?;
        if device {
            println!("Open {} and enter code: {}",string(&result,"verification_url"),string(&result,"user_code"));
        } else {
            let url=string(&result,"authorization_url");
            println!("Complete ChatGPT authorization in your browser.");
            let (program,args)=crate::browser::launcher(&url);
            if std::process::Command::new(program).args(args).spawn().is_err(){return Err(Error::client("Cannot open browser; use harness chatgpt login --device"));}
        }
        let wait=async {loop {tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let status=rpc.call("chatgpt.status",json!({})).await?;
            let state=string(&status,"login_state");
            if state=="complete" {println!("ChatGPT signed in. Select the chatgpt provider in settings.");return Ok(0);}
            if !state.starts_with("pending_"){return Err(Error::client(format!("ChatGPT sign-in did not complete: {}",one_line(&state))));}
        }};
        return tokio::select!{r=tokio::time::timeout(std::time::Duration::from_secs(920),wait)=>r.map_err(|_|Error::client("ChatGPT login timed out"))?,_=tokio::signal::ctrl_c()=>Err(Error::interrupted())};

    }
    if options.command == "settings" {
        let section = options
            .prompt
            .as_deref()
            .and_then(settings::SettingsSection::parse)
            .unwrap_or(settings::SettingsSection::All);
        let snap = settings::fetch(rpc, section).await;
        if options.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&snap.to_json(section))
                    .map_err(|e| Error::client(e.to_string()))?
            );
        } else {
            print!("{}", snap.to_text(section));
        }
        return Ok(0);
    }
    if options.command == "session" {
        return execute_session(options, rpc).await;
    }
    if options.command == "sessions" {
        let list = rpc.call("session.list", json!({"limit":500})).await?;
        println!("SESSION	STATE	ARCHIVED	LAST ACTIVE	TITLE	WORKSPACE");
        // The server sorts by last_active_at_ms and event gseq (not creation time).
        for item in list["items"].as_array().into_iter().flatten() {
            let last_active = item["last_active_at_ms"]
                .as_i64()
                .map(settings::format_timestamp_ms)
                .unwrap_or_else(|| "-".into());
            println!(
                "{}	{}	{}	{}	{}	{}",
                one_line(&string(item, "session_id")),
                one_line(&string(item, "state")),
                item["archived"],
                last_active,
                one_line(&string(item, "title")),
                one_line(&string(item, "workspace_path"))
            );
        }
        return Ok(0);
    }
    let session = if let Some(id) = options.session {
        id
    } else {
        let latest = if options.command == "chat" && !options.new {
            rpc.call("session.list", json!({"limit":1,"archived":false}))
                .await?["items"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(|v| v["session_id"].as_str())
                .map(str::to_owned)
        } else {
            None
        };
        if let Some(id) = latest {
            id
        } else {
            let cwd = options.cwd.unwrap_or(std::env::current_dir()?);
            let cwd = std::fs::canonicalize(cwd)?;
            let created = rpc
                .mutate(
                    "session.create",
                    json!({"workspace_path":cwd,"title":"CLI"}),
                )
                .await?;
            created["session_id"]
                .as_str()
                .ok_or_else(|| Error::client("session.create returned no session_id"))?
                .to_owned()
        }
    };
    eprintln!("Session: {}", one_line(&session));
    if options.command == "run" {
        let endpoint = RunEndpoint { url: &options.url, token };
        return Box::pin(turn(rpc, input, &session, options.prompt.unwrap(), options.json, options.no_stream, endpoint)).await;
    }
    Box::pin(chat(rpc, input, &session)).await
}
/// Follows the server's automatic fresh-window continuation after a finished run.
/// The server appends `context.bridge_auto_handoff_planned` (wake in ~5s),
/// `..._skipped` or `..._cancelled` under the finished run; a run that never wrote
/// a ledger entry cannot be continued, so it exits at once as before.
/// A run that ends at a batch boundary with background-job notices still queued is
/// followed too: the server opens the next run for them by itself.
#[derive(Default)]
struct WakeWatch {
    ledger_seen: bool,
    notices: Vec<String>,
    /// Other runs already started while ours was open, with their inputs: the next
    /// run's start can be logged just before the end of the one it continues.
    started: Vec<(String, Value)>,
    deadline: Option<tokio::time::Instant>,
}
impl WakeWatch {
    /// Upper bounds only for servers that never answer; normal paths end on an event.
    const DECISION: std::time::Duration = std::time::Duration::from_secs(15);
    const WAKE: std::time::Duration = std::time::Duration::from_secs(90);
    fn note(&mut self, kind: &str) { if kind == "context.bridge_ledger" { self.ledger_seen = true; } }
    /// True when the CLI must keep listening for a continuation after a clean finish.
    fn finished(&mut self, clean: bool, now: tokio::time::Instant) -> bool {
        let wait = if self.notices.is_empty() { self.ledger_seen.then_some(Self::DECISION) } else { Some(Self::WAKE) };
        self.deadline = wait.filter(|_| clean).map(|wait| now + wait);
        self.deadline.is_some()
    }
    /// Job notices the finished run left for the run the server starts next.
    fn note_finish(&mut self, data: &Value) {
        if data["reason"] != "batch_boundary" { return; }
        self.notices = data["pending_input_ids"].as_array().into_iter().flatten().filter_map(Value::as_str)
            .filter(|id| id.starts_with("jinp_notif-")).map(str::to_owned).collect();
    }
    /// The run that already continues the finished one, if its start came first.
    fn already_continued(&self) -> Option<String> {
        self.started.iter().find(|(_, inputs)| self.continues(inputs)).map(|(run, _)| run.clone())
    }
    /// True when a run started with these inputs continues the finished one.
    fn continues(&self, input_ids: &Value) -> bool {
        self.deadline.is_some() && input_ids.as_array().into_iter().flatten().filter_map(Value::as_str)
            .any(|id| id.starts_with("jinp_context-wake-") || self.notices.iter().any(|n| n == id))
    }
    /// True when waiting is over without a continuation.
    fn settled(&mut self, kind: &str, now: tokio::time::Instant) -> bool {
        if self.deadline.is_none() || !self.notices.is_empty() { return false; }
        match kind {
            "context.bridge_auto_handoff_planned" => { self.deadline = Some(now + Self::WAKE); false }
            "context.bridge_auto_handoff_skipped" | "context.bridge_auto_handoff_cancelled" => true,
            _ => false,
        }
    }
    fn resumed(&mut self) { *self = Self::default(); }
}

#[derive(Default)]
struct Output {
    wake: WakeWatch,
    run: Option<String>,
    rendered: HashMap<String, String>,
    thinking: HashSet<String>,
    tools: HashSet<String>,
    last_reply: String,
    denied: bool,
    stopped: bool,
    terminal: Option<i32>,
}
impl Output {
    fn render(&mut self, id: &str, text: &str) -> Result<()> {
        let old = self.rendered.entry(id.to_owned()).or_default();
        if let Some(suffix) = text.strip_prefix(old.as_str()) {
            print!("{}", clean(suffix));
        } else if text != old {
            print!("\n{}", clean(text));
        }
        *old = text.to_owned();
        std::io::stdout().flush()?;
        Ok(())
    }
}
#[derive(Default)]
struct LiveBlocks(HashMap<String, LiveBlock>);

struct AppliedDelta<'a> {
    block: &'a LiveBlock,
    prev_text_len: usize,
    prev_reasoning_len: usize,
    text_replaced: bool,
    reasoning_replaced: bool,
}

impl LiveBlocks {
    fn snapshot(&mut self, params: &Value) -> Option<&LiveBlock> {
        let block = LiveBlock::deserialize(params).ok()?;
        let id = block.message_id.clone();
        Some(self.0.entry(id).insert_entry(block).into_mut())
    }

    fn delta(&mut self, params: &Value) -> Option<&LiveBlock> {
        self.delta_applied(params).map(|a| a.block)
    }

    fn delta_applied(&mut self, params: &Value) -> Option<AppliedDelta<'_>> {
        let delta = LiveBlockDelta::deserialize(params).ok()?;
        let block = self.0.get_mut(&delta.message_id)?;
        let prev_text_len = block.text.len();
        let prev_reasoning_len = block.reasoning.len();
        let text_replaced = matches!(delta.text, Some(LiveFieldChange::Replace(_)));
        let reasoning_replaced = matches!(delta.reasoning, Some(LiveFieldChange::Replace(_)));
        block.apply_delta(delta).then_some(AppliedDelta {
            block,
            prev_text_len,
            prev_reasoning_len,
            text_replaced,
            reasoning_replaced,
        })
    }

    fn retire(&mut self, id: &str) {
        self.0.remove(id);
    }
}

async fn full_message(rpc: &Rpc, sid: &str, data: &Value) -> Result<String> {
    read_full_message(rpc, sid, data, None).await
}

#[cfg(test)]
async fn full_reasoning(rpc: &Rpc, sid: &str, data: &Value) -> Result<String> {
    read_message_field(rpc, sid, data, None, Some("reasoning")).await
}

async fn read_message_field_with_client(
    client: &rpc::RpcClient,
    sid: &str,
    message_id: &str,
    field: Option<&str>,
) -> Result<String> {
    let mut text = String::new();
    let mut offset = 0;
    loop {
        let mut params =
            json!({"session_id":sid,"message_id":message_id,"offset":offset,"limit":32768});
        if let Some(field) = field {
            params["field"] = json!(field);
        }
        let page = client.call("message.content", params).await?;
        text.push_str(&string(&page, "text"));
        match page["next_offset"].as_u64() {
            Some(next) if next > offset => offset = next,
            None => return Ok(text),
            _ => return Err(Error::client("Invalid message pagination")),
        }
    }
}

async fn read_full_message(
    rpc: &Rpc,
    sid: &str,
    data: &Value,
    endpoint: Option<&RunEndpoint<'_>>,
) -> Result<String> {
    if data["content_deferred"] != true {
        return Ok(string(data, "text"));
    }
    read_message_field(rpc, sid, data, endpoint, None).await
}

async fn read_message_field(
    rpc: &Rpc,
    sid: &str,
    data: &Value,
    endpoint: Option<&RunEndpoint<'_>>,
    field: Option<&str>,
) -> Result<String> {
    let mut text = String::new();
    let mut offset = 0;
    loop {
        let mut params = json!({"session_id":sid,"message_id":data["message_id"],"offset":offset,"limit":32768});
        if let Some(field) = field {
            params["field"] = json!(field);
        }
        let page = match endpoint {
            Some(endpoint) => endpoint.call(rpc, "message.content", params).await?,
            None => rpc.call("message.content", params).await?,
        };
        text.push_str(&string(&page, "text"));
        match page["next_offset"].as_u64() {
            Some(next) if next > offset => offset = next,
            None => return Ok(text),
            _ => return Err(Error::client("Invalid message pagination")),
        }
    }
}
struct RunEndpoint<'a> {
    url: &'a str,
    token: &'a str,
}

async fn retry_transport<T>(mut attempt: impl AsyncFnMut() -> Result<T>) -> Result<T> {
    let mut delay = Duration::from_millis(250);
    let mut retries = 5;
    loop {
        let result = tokio::select! {
            _ = tokio::signal::ctrl_c() => return Err(Error::interrupted()),
            result = async {
                tokio::time::sleep(delay).await;
                attempt().await
            } => result,
        };
        match result {
            Err(e) if e.kind == ErrorKind::Transport && retries > 0 => {
                retries -= 1;
                delay = (delay * 2).min(Duration::from_secs(5));
            }
            result => return result,
        }
    }
}

impl RunEndpoint<'_> {
    async fn call(&self, rpc: &Rpc, method: &str, params: Value) -> Result<Value> {
        match rpc.call(method, params.clone()).await {
            Err(e) if e.kind == ErrorKind::Transport => {}
            result => return result,
        }
        // Use an unsubscribed socket for the reply, so replay traffic cannot
        // fill the notification queue while we are waiting on this command.
        self.reconnect(async |replacement| {
            replacement.call(method, params.clone()).await
        }).await
    }

    async fn mutate(&self, rpc: &Rpc, method: &str, mut params: Value) -> Result<Value> {
        // Retries carry the same envelope; in particular turn.send must not enqueue twice.
        Rpc::add_command(&mut params)?;
        self.call(rpc, method, params).await
    }

    async fn reply(&self, rpc: &mut Rpc, data: &Value, decision: &str) -> Result<bool> {
        match self.mutate(rpc, "permission.reply", json!({"permission_id":data["permission_id"],"decision":decision})).await {
            Ok(result) => Ok(result["decision"] == "reject"),
            // A replayed permission may no longer exist after a daemon restart.
            Err(e) if e.kind == ErrorKind::Rpc(-32004) => Ok(false),
            Err(e) => Err(e),
        }
    }

    async fn reconnect<T>(&self, mut restore: impl AsyncFnMut(Rpc) -> Result<T>) -> Result<T> {
        retry_transport(async || {
            let replacement = Rpc::connect(self.url, self.token).await?;
            restore(replacement).await
        }).await
    }

    async fn resubscribe(&self, rpc: &mut Rpc, sid: &str, cursor: &mut Cursor) -> Result<()> {
        eprintln!("Run subscription disconnected; reconnecting (Ctrl+C exits while waiting).");
        *rpc = self.reconnect(async |replacement| {
            match replacement.start_subscription(sid, Some(cursor)).await {
                Ok(_) => {}
                Err(e) if matches!(e.kind, ErrorKind::Rpc(-32011 | -32012 | -32013)) => {
                    let accepted = replacement.start_subscription(sid, None).await?;
                    cursor.subscription_key = string(&accepted, "subscription_key");
                    // Keep de-duplication for expired cursors in the same log,
                    // not when this log has been rolled back or replaced.
                    if e.kind == ErrorKind::Rpc(-32013) || cursor.log_epoch != replacement.log_epoch {
                        cursor.log_epoch = replacement.log_epoch.clone();
                        cursor.gseq = "0".to_owned();
                    }
                }
                Err(e) => return Err(e),
            }
            Ok(replacement)
        }).await?;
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
                timeline.extend(events.into_iter().map(|event| json!({"jsonrpc":"2.0","method":"event","params":event})));
            }
            if let Value::Array(blocks) = event["params"]["live_blocks"].take() {
                timeline.extend(blocks.into_iter().map(|block| json!({"jsonrpc":"2.0","method":"stream.snapshot","params":block})));
            }
        } else {
            return Some(event);
        }
    }
}

async fn turn(
    rpc: &mut Rpc,
    input: &mut Input,
    sid: &str,
    prompt: String,
    json_output: bool,
    no_stream: bool,
    endpoint: RunEndpoint<'_>,
) -> Result<i32> {
    let (mut cursor, mut live_blocks) = rpc.subscribe(sid).await?;
    let mut written_live_revs = HashMap::new();
    let mut timeline = VecDeque::new();
    let summary = endpoint.call(rpc, "session.get", json!({"session_id":sid})).await?;
    let accepted = endpoint.mutate(rpc, "turn.send", json!({"session_id":sid,"expected_seq":summary["view_revision"],"content":[{"type":"text","text":prompt}],"delivery":"queue"})).await?;
    let input_id = accepted["input_id"]
        .as_str()
        .ok_or_else(|| Error::client("No input_id in acceptance"))?
        .to_owned();
    let mut output = Output::default();
    let mut approvals: VecDeque<Value> = VecDeque::new();
    loop {
        tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => {
                if output.stopped { return Err(Error::interrupted()); }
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
                            output.wake.resumed();
                            output.terminal = None;
                        } else if output.run.is_some() {
                            output.wake.started.push((string(data,"run_id"), data["input_ids"].clone()));
                        }
                    }
                    if output.run.is_none() { continue; }
                    // Durable events carry run_id at the top level; permission events do not.
                    if let Some(run) = params["run_id"].as_str().or_else(||data["run_id"].as_str()) { if Some(run) != output.run.as_deref() { continue; } }
                    if json_output { println!("{event}"); std::io::stdout().flush()?; }
                    output.wake.note(&kind);
                    if output.wake.settled(&kind, tokio::time::Instant::now()) { break; }
                    match kind.as_str() {
                        "permission.requested" => {
                            if input.eof || output.stopped { output.denied |= endpoint.reply(rpc, data, "reject").await?; }
                            else { if approvals.is_empty() { approval_prompt(data); } approvals.push_back(data.clone()); }
                        }
                        "permission.resolved" => {
                            output.denied |= matches!(data["decision"].as_str(), Some("reject" | "timeout"));
                            let before = approvals.len();
                            approvals.retain(|a| a["permission_id"] != data["permission_id"]);
                            if before != approvals.len() {
                                eprintln!("[approval resolved: {} ({})]", one_line(&string(data,"permission_id")), one_line(&string(data,"decision")));
                                if let Some(next) = approvals.front() { approval_prompt(next); }
                            }
                        }
                        "message.finalized" if !json_output && data["role"] == "assistant" => {
                            output.last_reply = read_full_message(rpc, sid, data, Some(&endpoint)).await?;
                        }
                        "run.finished" => {
                            let code = run_exit_code(data, output.stopped, output.denied);
                            output.terminal = Some(code);
                            if code == 4 {
                                eprintln!("Run paused for quota recovery; a resume is scheduled. Do not resubmit the task.");
                            } else if data["status"] != "succeeded" {
                                eprintln!("Run {}: {}", one_line(&string(data,"status")), one_line(&string(data,"reason")));
                            }
                            output.wake.note_finish(data);
                            if !output.wake.finished(code == 0, tokio::time::Instant::now()) { break; }
                            if let Some(run) = output.wake.already_continued() {
                                output.run = Some(run);
                                output.wake.resumed();
                                output.terminal = None;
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
        println!("{}", output.last_reply);
    }
    Ok(output.terminal.unwrap_or(1))
}
fn run_exit_code(data: &Value, stopped: bool, denied: bool) -> i32 {
    if stopped { return 130; }
    if !denied && matches!(data["status"].as_str(), Some("succeeded" | "cancelled"))
        && data["reason"] == harness_runtime::actor::RUN_FINISHED_REASON_QUOTA_PAUSED { return 4; }
    if data["status"] == "cancelled" { return 130; }
    if denied { return 3; }
    if data["status"] == "succeeded" { 0 } else { 1 }
}

#[test]
fn wake_watch_waits_only_for_a_planned_continuation() {
    let now = tokio::time::Instant::now();
    // No ledger written in the run: nothing can be scheduled, exit immediately.
    let mut w = WakeWatch::default();
    assert!(!w.finished(true, now));
    // Non-clean finish never waits.
    let mut w = WakeWatch::default();
    w.note("context.bridge_ledger");
    assert!(!w.finished(false, now));
    // Ledger written and clean finish: wait for the server's decision.
    let mut w = WakeWatch::default();
    w.note("context.bridge_ledger");
    assert!(w.finished(true, now));
    assert!(!w.settled("message.finalized", now));
    assert!(!w.settled("context.bridge_auto_handoff_planned", now));
    assert!(w.deadline.unwrap() > now + WakeWatch::DECISION);
    assert!(w.settled("context.bridge_auto_handoff_cancelled", now));
    // An explicit skip ends the wait.
    let mut w = WakeWatch::default();
    w.note("context.bridge_ledger");
    assert!(w.finished(true, now));
    assert!(w.settled("context.bridge_auto_handoff_skipped", now));
    // The continuation run starts fresh.
    w.resumed();
    assert!(w.deadline.is_none() && !w.ledger_seen);
}

#[test]
fn wake_watch_follows_queued_job_notices() {
    let now = tokio::time::Instant::now();
    let boundary = json!({"status":"succeeded","reason":"batch_boundary","pending_input_ids":["jinp_notif-job-1"]});
    let mut w = WakeWatch::default();
    w.note_finish(&boundary);
    assert!(w.finished(true, now));
    // A handoff decision must not end the wait for a queued notice.
    assert!(!w.settled("context.bridge_auto_handoff_skipped", now));
    assert!(!w.continues(&json!(["jinp_someone-else"])));
    assert!(w.continues(&json!(["jinp_notif-job-1"])));
    w.resumed();
    assert!(!w.continues(&json!(["jinp_notif-job-1"])) && !w.finished(true, now));
    // The next run may be logged as started before the finished one ends.
    let mut w = WakeWatch::default();
    w.started.push(("run-x".into(), json!(["jinp_someone-else"])));
    w.started.push(("run-2".into(), json!(["jinp_notif-job-1"])));
    assert_eq!(w.already_continued(), None);
    w.note_finish(&boundary);
    assert!(w.finished(true, now));
    assert_eq!(w.already_continued().as_deref(), Some("run-2"));
    // Stopped or failed runs, other inputs and other reasons still exit at once.
    let mut w = WakeWatch::default();
    w.note_finish(&boundary);
    assert!(!w.finished(false, now));
    for data in [json!({"reason":"batch_boundary","pending_input_ids":["jinp_user"]}), json!({"reason":"succeeded","pending_input_ids":["jinp_notif-job-1"]})] {
        let mut w = WakeWatch::default();
        w.note_finish(&data);
        assert!(!w.finished(true, now));
    }
}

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

// Some(None) reserves malformed /approve commands; they must never become prompts.
fn approval_command(line: &str) -> Option<Option<&'static str>> {
    let mut words = line.split_whitespace();
    if words.next()? != "/approve" { return None; }
    let choice = words.next().and_then(decision);
    Some(if words.next().is_none() { choice } else { None })
}
fn decision(line: &str) -> Option<&'static str> {
    match line.trim().to_ascii_lowercase().as_str() {
        "1" | "once" => Some("once"),
        "2" | "always" => Some("always"),
        "3" | "reject" | "deny" => Some("reject"),
        _ => None,
    }
}
#[test]
fn only_an_explicit_approval_command_reserves_chat_input() {
    for text in ["1", "reject", "once", "always", "deny"] {
        assert_eq!(approval_command(text), None, "must be ordinary chat: {text}");
    }
    assert_eq!(approval_command("/approve 1"), Some(Some("once")));
    assert_eq!(approval_command("/approve reject"), Some(Some("reject")));
    assert_eq!(approval_command("/approve"), Some(None));
    assert_eq!(approval_command("/approve once extra"), Some(None));
}
fn approval_prompt(data: &Value) {
    eprintln!(
        "[approval: {} {}] /approve once | always | reject [1/2/3]:",
        one_line(&string(data, "action")),
        one_line(&data["resources"].to_string())
    );
}
async fn reply(rpc: &mut Rpc, data: &Value, decision: &str) -> Result<bool> {
    let accepted = rpc
        .mutate(
            "permission.reply",
            json!({"permission_id":data["permission_id"],"decision":decision}),
        )
        .await?;
    Ok(accepted["decision"] == "reject")
}
fn parse_feature_value(raw: &str) -> Value {
    match raw {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        "null" => Value::Null,
        _ => raw
            .parse::<i64>()
            .map(Value::from)
            .unwrap_or_else(|_| Value::String(raw.to_owned())),
    }
}
fn parse_features_map(features: &[String], features_json: Option<&str>) -> Result<Option<Value>> {
    if features.is_empty() && features_json.is_none() {
        return Ok(None);
    }
    let mut map = match features_json {
        Some(raw) => match serde_json::from_str::<Value>(raw) {
            Ok(Value::Object(obj)) => obj,
            _ => return Err(Error::usage("--features-json expects a JSON object")),
        },
        None => serde_json::Map::new(),
    };
    for item in features {
        for pair in item.split(',') {
            let pair = pair.trim();
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair
                .split_once('=')
                .ok_or_else(|| Error::usage("Invalid --features entry; expected key=value"))?;
            let key = k.trim();
            if key.is_empty() {
                return Err(Error::usage("Invalid --features key"));
            }
            map.insert(key.to_owned(), parse_feature_value(v.trim()));
        }
    }
    Ok(Some(Value::Object(map)))
}
/// Build a manual `auto_tier_selection` patch without silently downgrading tier/effort to `low`.
fn build_no_auto_tier_selection(
    tier: Option<&str>,
    effort: Option<&str>,
    current: Option<&Value>,
) -> Value {
    let summary = current.map(|c| &c["summary"]);
    let resolved_tier = tier
        .filter(|s| !s.is_empty())
        .or_else(|| {
            summary
                .and_then(|s| s["baseline_tier"].as_str())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            summary
                .and_then(|s| s["auto_tier_selection"]["baseline_tier"].as_str())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            current
                .and_then(|c| c["auto_tier_selection"]["baseline_tier"].as_str())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("med");
    let resolved_effort = effort
        .filter(|s| !s.is_empty())
        .or_else(|| {
            summary
                .and_then(|s| s["thinking"].as_str())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            summary
                .and_then(|s| s["auto_tier_selection"]["baseline_effort"].as_str())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            current
                .and_then(|c| c["auto_tier_selection"]["baseline_effort"].as_str())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("medium");
    json!({
        "tier_auto": false,
        "effort_auto": false,
        "baseline_tier": resolved_tier,
        "baseline_effort": resolved_effort,
    })
}

async fn execute_session(options: Options, rpc: &mut Rpc) -> Result<i32> {
    let sub = options.prompt.as_deref().unwrap_or("");
    let features_val = parse_features_map(&options.features, options.features_json.as_deref())?;
    match sub {
        "create" => {
            let cwd = options.cwd.unwrap_or(std::env::current_dir()?);
            let cwd = std::fs::canonicalize(cwd)?;
            let mut params = json!({
                "workspace_path": cwd,
                "title": options.title.unwrap_or_else(|| "CLI".into()),
            });
            if let Some(fv) = features_val {
                params["features_override"] = fv;
            }
            if let Some(t) = &options.tier {
                params["baseline_tier"] = json!(t);
            }
            if let Some(p) = &options.policy {
                params["policy_id"] = json!(p);
            }
            let created = rpc.mutate("session.create", params).await?;
            let sid = created["session_id"]
                .as_str()
                .ok_or_else(|| Error::client("session.create returned no session_id"))?
                .to_owned();
            if options.effort.is_some() || options.no_auto_tier {
                let mut patch = serde_json::Map::new();
                if let Some(t) = &options.tier {
                    patch.insert("baseline_tier".into(), json!(t));
                }
                if let Some(e) = &options.effort {
                    patch.insert("thinking".into(), json!(e));
                }
                let mut expected_seq = created["seq"].as_str().unwrap_or("1").to_owned();
                if options.no_auto_tier {
                    // When --tier or --effort is omitted, fetch the session's actual server-assigned
                    // baseline tier and thinking effort instead of silently downgrading to `low`.
                    let current = if options.tier.is_none() || options.effort.is_none() {
                        let fetched = rpc.call("session.get", json!({"session_id": sid})).await?;
                        if let Some(rev) = fetched["view_revision"].as_str() {
                            expected_seq = rev.to_owned();
                        }
                        Some(fetched)
                    } else {
                        None
                    };
                    patch.insert(
                        "auto_tier_selection".into(),
                        build_no_auto_tier_selection(
                            options.tier.as_deref(),
                            options.effort.as_deref(),
                            current.as_ref(),
                        ),
                    );
                }
                rpc.mutate(
                    "session.update",
                    json!({
                        "session_id": sid,
                        "expected_seq": expected_seq,
                        "patch": Value::Object(patch),
                    }),
                )
                .await?;
            }
            if options.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&created)
                        .map_err(|e| Error::client(e.to_string()))?
                );
            } else {
                println!("{sid}");
            }
            Ok(0)
        }
        "set" => {
            let sid = options
                .session
                .or(options.target_id)
                .ok_or_else(|| Error::usage("session set requires a session ID"))?;
            let current = rpc.call("session.get", json!({"session_id": sid})).await?;
            let expected_seq = current["view_revision"]
                .as_str()
                .ok_or_else(|| Error::client("session.get returned no view_revision"))?
                .to_owned();
            let mut patch = serde_json::Map::new();
            if let Some(t) = &options.title {
                patch.insert("title".into(), json!(t));
            }
            if let Some(t) = &options.tier {
                patch.insert("baseline_tier".into(), json!(t));
            }
            if let Some(e) = &options.effort {
                patch.insert("thinking".into(), json!(e));
            }
            if let Some(p) = &options.policy {
                patch.insert("policy_id".into(), json!(p));
            }
            if let Some(fv) = features_val {
                patch.insert("features_patch".into(), fv);
            }
            if options.no_auto_tier {
                patch.insert(
                    "auto_tier_selection".into(),
                    build_no_auto_tier_selection(
                        options.tier.as_deref(),
                        options.effort.as_deref(),
                        Some(&current),
                    ),
                );
            }
            if patch.is_empty() {
                return Err(Error::usage("session set requires at least one option to update"));
            }
            let updated = rpc
                .mutate(
                    "session.update",
                    json!({
                        "session_id": sid,
                        "expected_seq": expected_seq,
                        "patch": Value::Object(patch),
                    }),
                )
                .await?;
            if options.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&updated)
                        .map_err(|e| Error::client(e.to_string()))?
                );
            } else {
                println!("Updated {sid}");
            }
            Ok(0)
        }
        "get" => {
            let sid = options
                .session
                .or(options.target_id)
                .ok_or_else(|| Error::usage("session get requires a session ID"))?;
            let result = rpc.call("session.get", json!({"session_id": sid})).await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result)
                    .map_err(|e| Error::client(e.to_string()))?
            );
            Ok(0)
        }
        _ => Err(Error::usage("Use harness session create|set|get")),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn parse(command: &str, args: &[&str]) -> Result<Options> {
        Options::parse(
            Some(command.into()),
            args.iter().map(|s| (*s).into()).collect(),
        )
    }
    #[test]
    fn arguments() {
        assert_eq!(Options::parse(None, vec![]).unwrap().command, "tui");
        assert_eq!(parse("tui", &["--new"]).unwrap().command, "tui");
        for command in ["chat","tui"] {
            let options=parse(command,&["--new","--cwd","."]).unwrap();
            assert!(options.new); assert_eq!(options.cwd,Some(PathBuf::from(".")));
            assert_eq!(parse(command,&["--session","existing"]).unwrap().session.as_deref(),Some("existing"));
        }
        let implicit=Options::parse(None,vec!["--new".into(),"--cwd".into(),".".into()]).unwrap();
        assert_eq!(implicit.command,"tui"); assert!(implicit.new);
        let json = parse("run", &["hello", "--json"]).unwrap();
        assert!(json.json && !json.no_stream);
        assert!(parse("run", &["--no-stream", "hello", "--json"]).unwrap().no_stream);
        assert!(parse("run", &["hello", "--no-stream"]).is_err());
        assert!(parse("session", &["get", "ses_123", "--json", "--no-stream"]).is_err());
        assert!(parse("run", &["hello", "--json", "--no-stream", "--no-stream"]).is_err());
        for (cmd, args) in [
            ("run", vec![]),
            ("chat", vec!["--cwd", "."]),
            ("chat", vec!["--new", "--session", "x"]),
            ("sessions", vec!["--json"]),
            ("run", vec!["hi", "--url", "http://user:secret@localhost:1"]),
        ] {
            assert!(parse(cmd, &args).is_err());
        }
    }
    #[test]
    fn chatgpt_auth_arguments() {
        assert!(parse("chatgpt", &["login", "--device", "--no-autostart"]).unwrap().device);
        assert!(parse("chatgpt", &["status"]).is_ok());
        for args in [vec![],vec!["invalid"],vec!["login","--session","id"]] {assert!(parse("chatgpt",&args).is_err());}
    }
    #[test]
    fn settings_arguments() {
        assert!(parse("settings", &[]).is_ok());
        assert!(parse("settings", &["--json"]).is_ok());
        for sec in settings::SECTION_NAMES {
            assert!(parse("settings", &[sec]).is_ok());
            assert!(parse("settings", &[sec, "--json", "--no-autostart"]).is_ok());
        }
        for bad in [
            vec!["unknown_section"],
            vec!["features", "extra"],
            vec!["--session", "s1"],
            vec!["--new"],
            vec!["--no-stream"],
        ] {
            let err = parse("settings", &bad).unwrap_err();
            assert_eq!(err.code, 2, "expected usage exit 2 for {bad:?}");
        }
    }
    #[test]
    fn approvals_and_terminal_safety() {
        assert_eq!(decision(" 2 "), Some("always"));
        assert_eq!(decision("yes"), None);
        assert_eq!(one_line("a\n\x1bb"), "a b");
    }
    #[test]
    fn session_subcommand_arguments() {
        let create = parse(
            "session",
            &[
                "create",
                "--cwd",
                ".",
                "--title",
                "smoke",
                "--features",
                "tool_surface_mode=compact_2,enable_prefetch=false",
                "--features",
                "targeted_verify=true",
                "--tier",
                "low",
                "--effort",
                "low",
                "--policy",
                "auto_approve",
                "--no-auto-tier",
                "--json",
            ],
        )
        .unwrap();
        assert_eq!(create.prompt.as_deref(), Some("create"));
        assert_eq!(create.tier.as_deref(), Some("low"));
        assert_eq!(create.effort.as_deref(), Some("low"));
        assert_eq!(create.policy.as_deref(), Some("auto_approve"));
        assert!(create.no_auto_tier);
        assert!(create.json);
        let parsed = parse_features_map(&create.features, None).unwrap().unwrap();
        assert_eq!(parsed["tool_surface_mode"], json!("compact_2"));
        assert_eq!(parsed["enable_prefetch"], json!(false));
        assert_eq!(parsed["targeted_verify"], json!(true));

        let set = parse("session", &["set", "ses_123", "--tier", "low", "--no-auto-tier"]).unwrap();
        assert_eq!(set.prompt.as_deref(), Some("set"));
        assert_eq!(set.target_id.as_deref(), Some("ses_123"));
        assert!(set.no_auto_tier);

        let get = parse("session", &["get", "--session", "ses_123", "--json"]).unwrap();
        assert_eq!(get.prompt.as_deref(), Some("get"));
        assert_eq!(get.session.as_deref(), Some("ses_123"));

        for args in [
            vec!["create", "--session", "ses_123"],
            vec!["set"],
            vec!["get", "ses_123", "--tier", "low"],
            vec!["set", "ses_123", "--cwd", "."],
        ] {
            assert!(parse("session", &args).is_err());
        }
    }

    #[test]
    fn no_auto_tier_preserves_server_default_and_never_downgrades_to_low() {
        let from_server = build_no_auto_tier_selection(
            None,
            None,
            Some(&json!({
                "summary": {
                    "baseline_tier": "high",
                    "thinking": "xhigh"
                }
            })),
        );
        assert_eq!(
            from_server,
            json!({
                "tier_auto": false,
                "effort_auto": false,
                "baseline_tier": "high",
                "baseline_effort": "xhigh",
            })
        );

        let fallback = build_no_auto_tier_selection(None, None, None);
        assert_eq!(fallback["baseline_tier"], "med");
        assert_eq!(fallback["baseline_effort"], "medium");
        assert_ne!(fallback["baseline_tier"], "low");

        let explicit = build_no_auto_tier_selection(
            Some("high"),
            None,
            Some(&json!({"summary": {"baseline_tier": "med", "thinking": "high"}})),
        );
        assert_eq!(explicit["baseline_tier"], "high");
        assert_eq!(explicit["baseline_effort"], "high");
    }

    #[tokio::test]
    async fn session_create_no_auto_tier_preserves_server_assigned_tier_and_effort() {
        use futures_util::{SinkExt, StreamExt};
        use std::sync::{Arc, Mutex};
        use tokio_tungstenite::tungstenite::{
            handshake::server::{Request, Response},
            Message,
        };

        let updates: Arc<Mutex<Vec<Value>>> = Arc::default();
        let updates_srv = updates.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_hdr_async(
                stream,
                |_req: &Request, mut resp: Response| {
                    resp.headers_mut()
                        .insert("Sec-WebSocket-Protocol", "harness.rpc.v1".parse().unwrap());
                    Ok(resp)
                },
            )
            .await
            .unwrap();
            let (mut sink, mut rx) = ws.split();
            while let Some(Ok(Message::Text(raw))) = rx.next().await {
                let req: Value = serde_json::from_str(&raw).unwrap();
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or("");
                let reply = match method {
                    "initialize" => json!({"jsonrpc":"2.0","id":id,"result":{"protocol_version":1,"log_epoch":"ep1"}}),
                    "session.create" => json!({"jsonrpc":"2.0","id":id,"result":{"session_id":"ses_new","seq":"1"}}),
                    "session.get" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "view_revision": "1",
                            "summary": {
                                "session_id": "ses_new",
                                "baseline_tier": "high",
                                "thinking": "high"
                            }
                        }
                    }),
                    "session.update" => {
                        updates_srv.lock().unwrap().push(req["params"].clone());
                        json!({"jsonrpc":"2.0","id":id,"result":{"seq":"2"}})
                    }
                    _ => json!({"jsonrpc":"2.0","id":id,"result":{}}),
                };
                sink.send(Message::Text(reply.to_string().into())).await.unwrap();
            }
        });

        let mut rpc = Rpc::connect(&format!("http://{addr}"), "tok").await.unwrap();
        let opts = parse("session", &["create", "--no-auto-tier"]).unwrap();
        let code = execute_session(opts, &mut rpc).await.unwrap();
        assert_eq!(code, 0);

        let recorded = updates.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1);
        let patch = &recorded[0]["patch"];
        assert!(
            patch.get("baseline_tier").is_none(),
            "must not overwrite baseline_tier when --tier was omitted: {patch}"
        );
        assert_eq!(
            patch["auto_tier_selection"],
            json!({
                "tier_auto": false,
                "effort_auto": false,
                "baseline_tier": "high",
                "baseline_effort": "high"
            })
        );
        drop(rpc);
        server.abort();
    }
}
