//! Usage: cargo run -p harness-server --bin handoff-replay -- --db <snapshot.sqlite>
//! Add --candidate <binary from a second build> for paired loss/gain counts.
use harness_server_export::offline_handoff_replay::{self, captured_report, report, scan, Sample};
use std::{
    io::{self, IsTerminal, Read, Write},
    path::PathBuf,
    process::{Command, Stdio},
};

const HELP: &str = "handoff-replay --db <checkpointed.sqlite> [--candidate <handoff-replay executable>] [--effective-window <tokens>] [--captured-packets <local.jsonl>]
Apply the same replay-tool commit to each target build to compare them. Pick only a trusted local
candidate executable. Use a stationary, checkpointed copy
of the database and its sibling blobs directory; this does not launch the app or a model.
JSON stdout contains aggregate numbers only. Sections count UTF-8 bytes including their labels;
unknown historical content is excluded from percentiles. Results separate main and child
sessions and replay configuration confidence. Defaults model the Claude bridge prepare
prompt, not the provider's serialized request. Paired counts use task-scoped exact matches.
Optional --captured-packets reads local JSONL with new_native_session and prompt (the exact first
SDK user text, not the system prompt). It reports captured overlap separately from replay.";

fn run() -> Result<(), &'static str> {
    let mut args = std::env::args_os().skip(1);
    let mut db = None;
    let mut candidate = None;
    let mut captures = None;
    let mut effective_window = 200_000u64;
    let mut worker = false;
    while let Some(arg) = args.next() {
        if arg == "--help" || arg == "-h" {
            eprintln!("{HELP}");
            return Ok(());
        } else if arg == "--db" && db.is_none() {
            db = Some(PathBuf::from(args.next().ok_or("missing database argument")?));
        } else if arg == "--candidate" && candidate.is_none() {
            candidate = Some(PathBuf::from(args.next().ok_or("missing alternate binary argument")?));
        } else if arg == "--captured-packets" && captures.is_none() {
            captures = Some(PathBuf::from(args.next().ok_or("missing captured packets argument")?));
        } else if arg == "--effective-window" {
            effective_window = args
                .next()
                .and_then(|v| v.to_str()?.parse().ok())
                .filter(|v| *v > 0)
                .ok_or("invalid effective window")?;
        } else if arg == "--worker" && !worker {
            worker = true;
        } else {
            return Err("invalid arguments; use --help");
        }
    }
    let db = db.ok_or("missing --db; use --help")?;
    let mut key = [0u8; 32];
    if worker {
        // Private pipe protocol: no raw texts, paths or IDs. No direct terminal export.
        if candidate.is_some() || captures.is_some() || io::stdin().is_terminal() || io::stdout().is_terminal() {
            return Err("invalid replay worker invocation");
        }
        io::stdin().read_exact(&mut key).map_err(|_| "replay worker handshake failed")?;
    } else {
        getrandom::getrandom(&mut key).map_err(|_| "could not initialize comparison")?;
    }
    if !offline_handoff_replay::compatible_wire_template() {
        return Err("this build changed the Claude window prompt format; update the replay adapter");
    }
    let rows =
        scan(&db, &key, effective_window).map_err(|_| "could not open or scan the checkpointed Minar database")?;
    if worker {
        return serde_json::to_writer(io::stdout().lock(), &rows).map_err(|_| "replay worker write failed");
    }
    let other = if let Some(binary) = candidate {
        let mut child = Command::new(binary)
            .arg("--worker")
            .arg("--db")
            .arg(&db)
            .arg("--effective-window")
            .arg(effective_window.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "could not start the alternate replay build")?;
        let wrote = child.stdin.take().is_some_and(|mut pipe| pipe.write_all(&key).is_ok());
        if !wrote {
            let _ = child.kill();
            let _ = child.wait();
            return Err("alternate replay handshake failed");
        }
        let result = child.wait_with_output().map_err(|_| "alternate replay did not finish")?;
        if !result.status.success() {
            return Err("alternate replay failed");
        }
        Some(
            serde_json::from_slice::<Vec<Sample>>(&result.stdout)
                .map_err(|_| "incompatible alternate replay output")?,
        )
    } else {
        None
    };
    let mut result = report(&rows, other.as_deref(), effective_window);
    if let Some(path) = captures {
        result["captured_first_packets"] = captured_report(&db, &path)?;
    }
    let mut stdout = io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, &result).map_err(|_| "could not write aggregate report")?;
    writeln!(stdout).map_err(|_| "could not finish aggregate report")
}

fn main() {
    if let Err(message) = run() {
        eprintln!("{message}");
        std::process::exit(1);
    }
}
