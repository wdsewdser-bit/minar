//! What the user typed: the usage text and the options of the client commands.

use super::{auth, clean, settings, Error, Result};
use std::collections::HashSet;
use std::path::PathBuf;

pub(super) const USAGE: &str = "Harness CLI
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
pub(super) struct Options {
    pub(super) command: String,
    pub(super) device: bool,
    pub(super) prompt: Option<String>,
    pub(super) target_id: Option<String>,
    pub(super) session: Option<String>,
    pub(super) new: bool,
    pub(super) cwd: Option<PathBuf>,
    pub(super) title: Option<String>,
    pub(super) tier: Option<String>,
    pub(super) effort: Option<String>,
    pub(super) policy: Option<String>,
    pub(super) no_auto_tier: bool,
    pub(super) features: Vec<String>,
    pub(super) features_json: Option<String>,
    pub(super) json: bool,
    pub(super) no_stream: bool,
    pub(super) no_autostart: bool,
    pub(super) url: String,
}
impl Options {
    pub(super) fn parse(command: Option<String>, args: Vec<String>) -> Result<Self> {
        let command = command.unwrap_or_else(|| "tui".into());
        if !matches!(
            command.as_str(),
            "tui" | "chat" | "run" | "sessions" | "session" | "settings" | "chatgpt" | "cache-keepalive"
        ) {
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
            url: std::env::var("HARNESS_URL").unwrap_or(crate::paths::default_url().map_err(Error::usage)?),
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
                    "--new" if matches!(options.command.as_str(), "chat" | "tui") => options.new = true,
                    "--json" if matches!(options.command.as_str(), "run" | "session" | "settings") => {
                        options.json = true
                    }
                    "--no-stream" if options.command == "run" => options.no_stream = true,
                    "--no-autostart" => options.no_autostart = true,
                    "--no-auto-tier" if options.command == "session" => options.no_auto_tier = true,
                    "--url" | "--session" | "--cwd" | "--title" | "--tier" | "--effort" | "--policy" | "--features"
                    | "--features-json" => {
                        let value = args
                            .next()
                            .filter(|v| !v.is_empty() && !v.starts_with("--"))
                            .ok_or_else(|| Error::usage("Missing option value"))?;
                        match arg.as_str() {
                            "--url" => options.url = value,
                            "--session" if matches!(options.command.as_str(), "tui" | "chat" | "run" | "session") => {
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
            } else if matches!(options.command.as_str(), "run" | "chatgpt" | "cache-keepalive" | "session" | "settings")
                && options.prompt.is_none()
            {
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
        if options.session.is_some() && options.new
            || (options.cwd.is_some() && options.command != "session" && !options.new)
        {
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
        if options.command == "chatgpt"
            && !matches!(options.prompt.as_deref(), Some("login" | "status" | "import" | "logout"))
        {
            return Err(Error::usage("Use harness chatgpt login [--device] | status | import | logout"));
        }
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
                    if sub == "get"
                        && (options.title.is_some()
                            || options.tier.is_some()
                            || options.effort.is_some()
                            || options.policy.is_some()
                            || options.no_auto_tier
                            || !options.features.is_empty()
                            || options.features_json.is_some())
                    {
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

#[cfg(test)]
pub(super) fn parse_arguments(command: &str, args: &[&str]) -> Result<Options> {
    Options::parse(Some(command.into()), args.iter().map(|arg| (*arg).to_owned()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::settings;

    #[test]
    fn arguments() {
        assert_eq!(Options::parse(None, vec![]).unwrap().command, "tui");
        assert_eq!(parse_arguments("tui", &["--new"]).unwrap().command, "tui");
        for command in ["chat", "tui"] {
            let options = parse_arguments(command, &["--new", "--cwd", "."]).unwrap();
            assert!(options.new);
            assert_eq!(options.cwd, Some(PathBuf::from(".")));
            assert_eq!(
                parse_arguments(command, &["--session", "existing"]).unwrap().session.as_deref(),
                Some("existing")
            );
        }
        let implicit = Options::parse(None, vec!["--new".into(), "--cwd".into(), ".".into()]).unwrap();
        assert_eq!(implicit.command, "tui");
        assert!(implicit.new);
        let json = parse_arguments("run", &["hello", "--json"]).unwrap();
        assert!(json.json && !json.no_stream);
        assert!(parse_arguments("run", &["--no-stream", "hello", "--json"]).unwrap().no_stream);
        assert!(parse_arguments("run", &["hello", "--no-stream"]).is_err());
        assert!(parse_arguments("session", &["get", "ses_123", "--json", "--no-stream"]).is_err());
        assert!(parse_arguments("run", &["hello", "--json", "--no-stream", "--no-stream"]).is_err());
        for (cmd, args) in [
            ("run", vec![]),
            ("chat", vec!["--cwd", "."]),
            ("chat", vec!["--new", "--session", "x"]),
            ("sessions", vec!["--json"]),
            ("run", vec!["hi", "--url", "http://user:secret@localhost:1"]),
        ] {
            assert!(parse_arguments(cmd, &args).is_err());
        }
    }
    #[test]
    fn chatgpt_auth_arguments() {
        assert!(parse_arguments("chatgpt", &["login", "--device", "--no-autostart"]).unwrap().device);
        assert!(parse_arguments("chatgpt", &["status"]).is_ok());
        for args in [vec![], vec!["invalid"], vec!["login", "--session", "id"]] {
            assert!(parse_arguments("chatgpt", &args).is_err());
        }
    }
    #[test]
    fn settings_arguments() {
        assert!(parse_arguments("settings", &[]).is_ok());
        assert!(parse_arguments("settings", &["--json"]).is_ok());
        for sec in settings::SECTION_NAMES {
            assert!(parse_arguments("settings", &[sec]).is_ok());
            assert!(parse_arguments("settings", &[sec, "--json", "--no-autostart"]).is_ok());
        }
        for bad in [
            vec!["unknown_section"],
            vec!["features", "extra"],
            vec!["--session", "s1"],
            vec!["--new"],
            vec!["--no-stream"],
        ] {
            let err = parse_arguments("settings", &bad).unwrap_err();
            assert_eq!(err.code, 2, "expected usage exit 2 for {bad:?}");
        }
    }
}
