//! Thin terminal client. No provider, store or runtime is instantiated here.
mod approval;
mod auth;
mod bootstrap;
mod chat;
mod commands;
mod ctrl_c;
mod endpoint;
mod fields;
mod input;
mod live_blocks;
mod messages;
mod options;
mod rpc;
mod run;
mod session;
mod settings;
pub(crate) mod style;
mod text;
pub mod tui;
mod wake;

use self::{commands::execute, input::Input, options::Options, rpc::Rpc};
use serde_json::Value;
use std::fmt;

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
    fn transport(message: impl Into<String>) -> Self {
        Self { kind: ErrorKind::Transport, ..Self::client(message) }
    }
    fn client(message: impl Into<String>) -> Self {
        Self { code: 1, message: message.into(), kind: ErrorKind::Other }
    }
    fn usage(message: impl Into<String>) -> Self {
        Self { code: 2, message: message.into(), kind: ErrorKind::Other }
    }
    fn interrupted() -> Self {
        Self { code: 130, message: "Interrupted".into(), kind: ErrorKind::Other }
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

pub async fn entry(command: Option<String>, args: Vec<String>) -> i32 {
    // Git Bash / script launchers may propagate the Windows ignore-Ctrl+C flag.
    // Clear only that inherited flag; Tokio owns the actual console handler.
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 0);
    }
    if command.as_deref().is_some_and(|s| matches!(s, "--version" | "-V")) {
        println!("harness {} ({})", env!("CARGO_PKG_VERSION"), harness_server::backend_build_commit());
        return 0;
    }
    let is_help = |word: &str| matches!(word, "--help" | "-h");
    let about = match command.as_deref() {
        Some("help") => Some(args.first().map(String::as_str)),
        Some(word) if is_help(word) => Some(None),
        // The words behind "--" are a prompt, whatever they say.
        _ if args.iter().take_while(|word| *word != "--").any(|word| is_help(word)) => Some(command.as_deref()),
        _ => None,
    };
    if let Some(name) = about {
        let paint = style::Paint::stdout();
        let text = match name {
            Some(name) => crate::help::command(name, paint).ok_or_else(|| options::unknown_command(name)),
            None => Ok(crate::help::all(paint)),
        };
        return match text {
            Ok(text) => {
                print!("{text}");
                0
            }
            Err(error) => report(&error),
        };
    }
    let result = async {
        let options = Options::parse(command, args)?;
        let mut input = if options.command == "tui" { Input::auth_only() } else { Input::start() };
        bootstrap::ensure_server(&options.url, options.no_autostart).await?;
        let mut token = auth::credential(&options.url, &mut input, false).await?;
        let mut rpc = match Rpc::connect(&options.url, &token).await {
            Ok(rpc) => rpc,
            Err(error) if auth::is_loopback(&options.url) && error.message == "LOCAL_AUTH_REQUIRED" => {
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
        Err(error) => report(&error),
    }
}
/// Writes the error and returns its exit code.
fn report(error: &Error) -> i32 {
    eprintln!("{} {}", style::Paint::stderr().bad("harness:"), clean(&error.message));
    error.code
}

fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t')).collect()
}
fn one_line(text: &str) -> String {
    clean(text).split_whitespace().collect::<Vec<_>>().join(" ")
}
fn string(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or("").to_owned()
}
