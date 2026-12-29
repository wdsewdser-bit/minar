//! What the user typed: the usage text and the options of the client commands.

use super::{auth, clean, settings, Error, Result};
use std::collections::HashSet;
use std::path::PathBuf;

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
pub(super) fn unknown_command(name: &str) -> Error {
    Error::usage(format!("Unknown command {name}. harness --help lists the commands"))
}

impl Options {
    pub(super) fn parse(command: Option<String>, args: Vec<String>) -> Result<Self> {
        let command = command.unwrap_or_else(|| "tui".into());
        if !matches!(
            command.as_str(),
            "tui" | "chat" | "run" | "sessions" | "session" | "settings" | "chatgpt" | "cache-keepalive"
        ) {
            return Err(unknown_command(&command));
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
            url: String::new(),
        };
        let mut url = None;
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
                    return Err(Error::usage(format!("{arg} is given twice")));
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
                            .ok_or_else(|| Error::usage(format!("{arg} needs a value")))?;
                        match arg.as_str() {
                            "--url" => url = Some(value),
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
                            _ => {
                                return Err(Error::usage(format!(
                                    "{arg} does not belong to harness {}",
                                    options.command
                                )))
                            }
                        }
                    }
                    _ => {
                        return Err(Error::usage(format!(
                            "Unknown option {arg} of harness {0}; harness {0} --help lists the options",
                            options.command
                        )))
                    }
                }
            } else if matches!(options.command.as_str(), "run" | "chatgpt" | "cache-keepalive" | "session" | "settings")
                && options.prompt.is_none()
            {
                options.prompt = Some(arg);
            } else if options.command == "session" && options.target_id.is_none() {
                options.target_id = Some(arg);
            } else {
                let hint = if options.command == "run" { "; put a prompt of several words in quotes" } else { "" };
                return Err(Error::usage(format!("Unexpected argument {arg}{hint}")));
            }
        }
        if options.no_stream && !options.json {
            return Err(Error::usage("--no-stream only works together with --json"));
        }
        if options.command == "run" && options.prompt.as_ref().is_none_or(|p| p.trim().is_empty()) {
            return Err(Error::usage("What is the task? For example: harness run \"Find out why the tests fail\""));
        }
        if options.session.is_some() && options.new
            || (options.cwd.is_some() && options.command != "session" && !options.new)
        {
            return Err(Error::usage("Use either --session ID or --new. --cwd DIR goes with --new"));
        }
        if options.command == "settings" {
            if let Some(sec) = options.prompt.as_deref() {
                if settings::SettingsSection::parse(sec).is_none() {
                    return Err(Error::usage(format!(
                        "Unknown settings section '{}'. Available: {}",
                        clean(sec),
                        settings::section_names()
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
            let sub = options
                .prompt
                .as_deref()
                .ok_or_else(|| Error::usage("What should be done? Use harness session create, set ID or get ID"))?;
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
                        return Err(Error::usage("Which session? harness sessions lists the IDs"));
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
                _ => return Err(Error::usage("Use harness session create, set ID or get ID")),
            }
        }
        let url = server_url(url, std::env::var("HARNESS_URL").ok(), crate::paths::default_url)?;
        options.url = auth::normalize_url(&url)?;
        Ok(options)
    }
}

/// The default port is not looked at, and cannot be wrong, when an address is given.
fn server_url(
    given: Option<String>,
    environment: Option<String>,
    default: impl FnOnce() -> std::result::Result<String, String>,
) -> Result<String> {
    given.or(environment).map_or_else(|| default().map_err(Error::usage), Ok)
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
    fn a_wrong_option_is_named_in_the_error() {
        for (args, message) in [
            (vec!["hi", "--frob"], "Unknown option --frob of harness run; harness run --help lists the options"),
            (vec!["hi", "--url"], "--url needs a value"),
            (vec!["hi", "--url", "--json"], "--url needs a value"),
            (vec!["hi", "--json", "--json"], "--json is given twice"),
            (vec!["hi", "--title", "x"], "--title does not belong to harness run"),
            (vec!["hi", "there"], "Unexpected argument there; put a prompt of several words in quotes"),
        ] {
            let error = parse_arguments("run", &args).unwrap_err();
            assert_eq!((error.code, &*error.message), (2, message));
        }
    }
    #[test]
    fn a_given_address_wins_and_a_wrong_default_port_does_not_matter_then() {
        let bad = || Err("HARNESS_PORT must be 1..65535".to_owned());
        assert_eq!(server_url(Some("http://a".into()), Some("http://b".into()), bad).unwrap(), "http://a");
        assert_eq!(server_url(None, Some("http://b".into()), bad).unwrap(), "http://b");
        assert_eq!(server_url(None, None, bad).unwrap_err().code, 2);
        assert_eq!(server_url(None, None, || Ok("http://c".into())).unwrap(), "http://c");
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
        for sec in settings::INDIVIDUAL_SECTIONS.iter().map(|section| section.key()) {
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
