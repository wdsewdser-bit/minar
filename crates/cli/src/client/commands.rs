//! The commands that ask the server once and print the answer.

use super::{
    auth, chat::chat, ctrl_c::CtrlC, endpoint::RunEndpoint, input::Input, one_line, options::Options, rpc::Rpc,
    run::turn, session::execute_session, settings, string, Error, Result,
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
            let config: Value = serde_json::from_str(&raw)
                .map_err(|_| Error::usage("cache-keepalive expects a JSON settings patch"))?;
            rpc.call("cache.keepalive.set", json!({"config":config})).await?
        } else {
            rpc.call("cache.keepalive.get", json!({})).await?
        };
        println!("{}", serde_json::to_string_pretty(&value).map_err(|e| Error::client(e.to_string()))?);
        return Ok(0);
    }
    if options.command == "chatgpt" {
        let action = options.prompt.as_deref().unwrap_or("status");
        if action != "login" {
            let result = rpc.call(&format!("chatgpt.{action}"), json!({})).await?;
            println!("{}", result);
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
            print!("{}", snap.to_text(section));
        }
        return Ok(0);
    }
    if options.command == "session" {
        return execute_session(options, rpc).await;
    }
    let list = rpc.call("session.list", json!({"limit":MOST_SESSIONS})).await?;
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
    if list["items"].as_array().is_some_and(|items| items.len() >= MOST_SESSIONS) {
        eprintln!("Only the {MOST_SESSIONS} sessions used last are listed. The web page finds older ones.");
    }
    Ok(0)
}
