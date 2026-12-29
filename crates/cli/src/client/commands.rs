//! The commands that ask the server once and print the answer.

use super::{
    auth,
    chat::chat,
    ctrl_c::CtrlC,
    endpoint::RunEndpoint,
    fields,
    input::Input,
    one_line,
    options::Options,
    rpc::Rpc,
    run::turn,
    session::execute_session,
    settings, string,
    style::{stdout_is_terminal, terminal_width, Paint},
    text::{pad, width},
    Error, Result,
};
use serde_json::{json, Value};
use std::time::Duration;

/// The server lists no more than this.
const MOST_SESSIONS: usize = 500;

pub(super) async fn execute(options: Options, token: &str, rpc: &mut Rpc, input: &mut Input) -> Result<i32> {
    if !matches!(options.command.as_str(), "run" | "chat") {
        let mut ctrl_c = CtrlC::listen()?;
        return tokio::select! {
            result = answer(options, rpc) => result,
            () = ctrl_c.pressed() => Err(Error::interrupted()),
        };
    }
    let session = if let Some(id) = options.session {
        id
    } else {
        let latest = if options.command == "chat" && !options.new {
            rpc.call("session.list", json!({"limit":1,"archived":false})).await?["items"]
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
            let created = rpc.mutate("session.create", json!({"workspace_path":cwd,"title":"CLI"})).await?;
            created["session_id"]
                .as_str()
                .ok_or_else(|| Error::client("session.create returned no session_id"))?
                .to_owned()
        }
    };
    eprintln!("Session: {}", one_line(&session));
    if options.command == "run" {
        let endpoint = RunEndpoint { url: &options.url, token };
        return Box::pin(turn(
            rpc,
            input,
            &session,
            options.prompt.unwrap(),
            options.json,
            options.no_stream,
            endpoint,
        ))
        .await;
    }
    Box::pin(chat(rpc, input, &session)).await
}

/// The commands that ask once and print.
async fn answer(options: Options, rpc: &mut Rpc) -> Result<i32> {
    if options.command == "cache-keepalive" {
        let value = if let Some(raw) = options.prompt {
            let config: Value = serde_json::from_str(&raw).map_err(|_| {
                Error::usage("cache-keepalive takes a JSON object, for example '{\"max_idle_keepalives\":0}'")
            })?;
            rpc.call("cache.keepalive.set", json!({"config":config})).await?
        } else {
            rpc.call("cache.keepalive.get", json!({})).await?
        };
        if stdout_is_terminal() {
            print!("{}", fields::text(&fields::json_fields(&value), Paint::stdout(), terminal_width()));
        } else {
            println!("{}", serde_json::to_string_pretty(&value).map_err(|e| Error::client(e.to_string()))?);
        }
        return Ok(0);
    }
    if options.command == "chatgpt" {
        let action = options.prompt.as_deref().unwrap_or("status");
        if action != "login" {
            let result = rpc.call(&format!("chatgpt.{action}"), json!({})).await?;
            if stdout_is_terminal() {
                print!("{}", fields::text(&fields::json_fields(&result), Paint::stdout(), terminal_width()));
            } else {
                println!("{}", result);
            }
            return Ok(0);
        }
        let device = options.device || !auth::is_loopback(&options.url);
        let result = rpc.call("chatgpt.login", json!({"method":if device{"device"}else{"browser"}})).await?;
        if device {
            println!("Open {} and enter code: {}", string(&result, "verification_url"), string(&result, "user_code"));
        } else {
            let url = string(&result, "authorization_url");
            match crate::browser::open(&url) {
                Ok(()) => println!("Complete ChatGPT authorization in your browser."),
                Err(_) => println!(
                    "Open this address in a browser of this computer, or use harness chatgpt login --device:\n{}",
                    one_line(&url)
                ),
            }
        }
        let wait = async {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let status = rpc.call("chatgpt.status", json!({})).await?;
                let state = string(&status, "login_state");
                if state == "complete" {
                    println!("ChatGPT signed in. Select the chatgpt provider in settings.");
                    return Ok(0);
                }
                if !state.starts_with("pending_") {
                    return Err(Error::client(format!("ChatGPT sign-in did not complete: {}", one_line(&state))));
                }
            }
        };
        return tokio::time::timeout(Duration::from_secs(920), wait)
            .await
            .map_err(|_| Error::client("ChatGPT login timed out"))?;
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
                serde_json::to_string_pretty(&snap.to_json(section)).map_err(|e| Error::client(e.to_string()))?
            );
        } else {
            print!("{}", settings::for_terminal(&snap.to_text(section)));
        }
        return Ok(0);
    }
    if options.command == "session" {
        return execute_session(options, rpc).await;
    }
    let list = rpc.call("session.list", json!({"limit":MOST_SESSIONS})).await?;
    if stdout_is_terminal() {
        let items = list["items"].as_array().map_or(&[][..], Vec::as_slice);
        print!("{}", session_table(items, terminal_width(), Paint::stdout()));
    } else {
        println!("SESSION	STATE	ARCHIVED	LAST ACTIVE	TITLE	WORKSPACE");
        // The server sorts by last_active_at_ms and event gseq (not creation time).
        for item in list["items"].as_array().into_iter().flatten() {
            let last_active =
                item["last_active_at_ms"].as_i64().map(settings::format_timestamp_ms).unwrap_or_else(|| "-".into());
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
    }
    if list["items"].as_array().is_some_and(|items| items.len() >= MOST_SESSIONS) {
        eprintln!("Only the {MOST_SESSIONS} sessions used last are listed. The web page finds older ones.");
    }
    Ok(0)
}

fn session_table(sessions: &[Value], cells: usize, paint: Paint) -> String {
    const HEAD: [&str; 5] = ["TITLE", "STATE", "LAST ACTIVE (UTC)", "ID", "DIRECTORY"];
    if sessions.is_empty() {
        return "No sessions yet. Start one with harness, harness chat or harness run \"PROMPT\"\n".into();
    }
    let rows: Vec<[String; 5]> = sessions
        .iter()
        .map(|item| {
            let state = if item["archived"] == true { "archived".into() } else { one_line(&string(item, "state")) };
            let active = item["last_active_at_ms"].as_i64().map(settings::format_timestamp_ms);
            let active =
                active.map_or_else(|| "-".into(), |time| time.chars().take("2026-01-31 12:00".len()).collect());
            let text = |key| one_line(&string(item, key));
            [text("title"), state, active, text("session_id"), text("workspace_path")]
        })
        .collect();
    let mut widths: [usize; 5] =
        std::array::from_fn(|c| rows.iter().map(|row| width(&row[c])).max().unwrap_or(0).max(HEAD[c].len()));
    // The ID is there to be copied, so the others make room for it.
    let fixed = widths[1] + widths[2] + widths[3] + 8;
    if cells < fixed + 21 {
        let title = cells.saturating_sub(widths[1] + widths[2] + 5);
        let row = |row: &[String; 5]| {
            let [name, state, active, id, _] = row;
            let name = paint.bold(&pad(name, title));
            format!("{name}  {}  {active}\n  {}\n", paint.dim(&pad(state, widths[1])), paint.dim(id))
        };
        return rows.iter().map(row).collect();
    }
    widths[0] = widths[0].min(cells.saturating_sub(fixed + 1).clamp(12, 44));
    widths[4] = widths[4].min(cells.saturating_sub(fixed + widths[0] + 1));
    if widths[4] < HEAD[4].len() {
        widths[4] = 0;
    }
    let line = |row: [&str; 5], styles: [fn(Paint, &str) -> String; 5]| {
        let columns = (0..5).filter(|c| widths[*c] > 0).map(|c| styles[c](paint, &pad(row[c], widths[c])));
        columns.collect::<Vec<_>>().join("  ").trim_end().to_owned() + "\n"
    };
    let mut table = line(HEAD, [Paint::dim; 5]);
    for row in &rows {
        let state = match row[1].as_str() {
            "running" => Paint::accent,
            _ => Paint::dim,
        };
        table +=
            &line(std::array::from_fn(|c| row[c].as_str()), [Paint::bold, state, Paint::dim, Paint::same, Paint::dim]);
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sessions_line_up_and_keep_their_whole_id() {
        let session = |id: &str, title: &str, state: &str, archived: bool| {
            json!({"session_id": id, "title": title, "state": state, "archived": archived,
                "last_active_at_ms": 1_700_000_000_000_i64, "workspace_path": "/home/me/project"})
        };
        let sessions = [
            session("ses_0123456789", "修复登录流程和其他很多很多的问题", "running", false),
            session("ses_1", "Notes", "idle", true),
        ];
        for (cells, title, directory) in
            [(70, "修复登录流程和其他很…", false), (120, "修复登录流程和其他很多很多的问题", true)]
        {
            let table = session_table(&sessions, cells, Paint::plain());
            let lines: Vec<&str> = table.lines().collect();
            assert!(lines.iter().all(|line| width(line) <= cells), "{table}");
            assert!(lines[1].starts_with(title) && lines[1].contains("ses_0123456789"), "{table}");
            assert_eq!(lines[1].contains("/home/me/project"), directory, "{table}");
            let place = |line: &str, text: &str| width(&line[..line.find(text).unwrap()]);
            assert_eq!(place(lines[0], "STATE"), place(lines[1], "running"), "{table}");
            assert_eq!(place(lines[1], "running"), place(lines[2], "archived"), "{table}");
        }
        assert_eq!(
            session_table(&sessions[1..], 40, Paint::plain()),
            "Notes       archived  2023-11-14 22:13\n  ses_1\n"
        );
        assert!(session_table(&[], 80, Paint::plain()).starts_with("No sessions yet"));
    }
}
