//! The `harness` program: picks the command and reports its outcome.
//!
//! `main.rs` only starts it, so everything is compiled and tested once, as this library.

pub mod client;
pub mod config;

mod backup_verify;
mod browser;
mod build_identity;
mod files;
mod help;
mod hot;
mod hot_brain;
mod hot_bridge;
mod hot_http;
mod hot_ipc;
mod hot_managed;
mod hot_process;
mod hot_switch;
mod ops;
mod paths;
mod serve;
mod shutdown;

use client::style::Paint;
use std::{error::Error, fmt, future::Future, path::PathBuf, pin::Pin, process::ExitCode};

type CliResult = Result<(), Box<dyn Error>>;

/// The command line is wrong. The exit code is 2, as for the client commands.
#[derive(Debug)]
struct Usage(String);

impl fmt::Display for Usage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for Usage {}

/// Runs the command that the arguments name; they come without the name of the program.
pub async fn run_program(mut args: impl Iterator<Item = String>) -> ExitCode {
    harness_server::set_backend_build_commit(build_identity::compiled_commit());
    let command = args.next();
    match run(command, args.collect()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{} {error}", Paint::stderr().bad("harness:"));
            ExitCode::from(if error.is::<Usage>() { 2 } else { 1 })
        }
    }
}

async fn run(command: Option<String>, args: Vec<String>) -> CliResult {
    let asks_for_help = matches!(args.as_slice(), [flag] if flag == "--help" || flag == "-h");
    match command.as_deref() {
        Some(name @ ("vacuum" | "deploy" | "build-commit" | "serve")) if asks_for_help => {
            print!("{}", help::command(name, Paint::stdout()).unwrap_or_default());
            Ok(())
        }
        Some("backup") => std::process::exit(backup_verify::entry(&args)),
        Some("vacuum") => match args.as_slice() {
            [flag, dir] if flag == "--data-dir" && !dir.is_empty() => {
                Ok(harness_store::Store::vacuum_database(std::path::Path::new(dir))?)
            }
            _ => Err(Usage(
                "Usage: harness vacuum --data-dir DIR (run while idle; allow 2x database size in free space)".into(),
            )
            .into()),
        },
        Some("build-commit") => build_identity::report(&args),
        Some("ops") => ops::entry(args),
        Some("keeper") => keeper_entry(args).await,
        Some("deploy") => match args.as_slice() {
            [hot, release, flag, endpoint] if hot == "--hot" && flag == "--keeper-ipc" => {
                println!("{}", hot::queue_deploy(endpoint, std::path::Path::new(release), None).await?);
                Ok(())
            }
            _ => Err(Usage("Usage: harness deploy --hot <staged-release> --keeper-ipc <local-endpoint>".into()).into()),
        },
        Some("serve") => server_entry(args, None).await,
        Some("__keeper_brain") => {
            let mut args = args.into_iter();
            let mode = args.next().ok_or("missing brain mode")?;
            let endpoint = args.next().ok_or("missing keeper endpoint")?;
            let release = PathBuf::from(args.next().ok_or("missing staged release")?);
            let mut commands = hot_brain::read_commands();
            if commands.recv().await.as_ref().and_then(|x| x["op"].as_str()) != Some("start") {
                return Err("managed brain not started by supervisor".into());
            }
            server_entry(args.collect(), Some(serve::Brain { mode, endpoint, release, commands })).await
        }
        _ => {
            let code = client::entry(command, args).await;
            std::process::exit(code);
        }
    }
}

// Construct and box host futures outside the dispatcher's stack frame. In a debug build
// that frame is already active when the CLI client's reconnect path needs the Windows stack.
#[inline(never)]
fn keeper_entry(args: Vec<String>) -> Pin<Box<impl Future<Output = CliResult>>> {
    Box::pin(hot::entry(args))
}

#[inline(never)]
fn server_entry(args: Vec<String>, brain: Option<serve::Brain>) -> Pin<Box<impl Future<Output = CliResult>>> {
    Box::pin(serve::serve(args, brain))
}
