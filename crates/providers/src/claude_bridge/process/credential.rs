//! A Claude credential in a mounted file, for a run without a user who signed in.
//!
//! It is only read when the bridge starts, and only the environment of the bridge gets it: never a command line, never
//! a log.

use std::path::Path;
use std::process::Command;

use harness_types::ProviderError;

/// Everything else the Claude programs could sign in with, or be sent elsewhere by.
const OTHER_WAYS_IN: [&str; 6] = [
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
];

pub(super) enum Credential {
    ApiKey(String),
    LoginToken(String),
}

impl Credential {
    pub(super) fn mounted() -> Result<Option<Self>, ProviderError> {
        let api_key = std::env::var_os("HARNESS_CLAUDE_API_KEY_FILE");
        let login_token = std::env::var_os("HARNESS_CLAUDE_OAUTH_TOKEN_FILE");
        let credential = match (api_key, login_token) {
            (None, None) => return Ok(None),
            (Some(_), Some(_)) => Err("choose only one mounted Claude credential"),
            (Some(file), None) => {
                read(Path::new(&file)).map(Self::ApiKey).ok_or("Claude API key file is unreadable or invalid")
            }
            (None, Some(file)) => {
                read(Path::new(&file)).map(Self::LoginToken).ok_or("Claude OAuth token file is unreadable or invalid")
            }
        };
        credential.map(Some).map_err(|message| ProviderError::Protocol { message: message.into() })
    }

    pub(super) fn secret(&self) -> &str {
        match self {
            Self::ApiKey(secret) | Self::LoginToken(secret) => secret,
        }
    }

    /// Makes this the only credential in the environment of `command`.
    pub(super) fn give_to(&self, command: &mut Command) {
        for name in OTHER_WAYS_IN {
            command.env_remove(name);
        }
        match self {
            Self::ApiKey(key) => command
                .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
                .env_remove("ANTHROPIC_BASE_URL")
                .env_remove("HARNESS_CLAUDE_API_KEY_FILE")
                .env("ANTHROPIC_API_KEY", key)
                .env("HARNESS_CLAUDE_API_KEY_MODE", "1"),
            Self::LoginToken(token) => command
                .env_remove("ANTHROPIC_API_KEY")
                .env_remove("HARNESS_CLAUDE_API_KEY_MODE")
                .env_remove("HARNESS_CLAUDE_OAUTH_TOKEN_FILE")
                .env("CLAUDE_CODE_OAUTH_TOKEN", token),
        };
    }
}

fn read(file: &Path) -> Option<String> {
    parse(&std::fs::read_to_string(file).ok()?)
}

/// One line of printable characters.
fn parse(raw: &str) -> Option<String> {
    let secret = raw.trim_end_matches(['\r', '\n']);
    (!secret.is_empty() && secret.bytes().all(|b| b.is_ascii_graphic())).then(|| secret.to_owned())
}

#[test]
fn a_file_that_is_not_one_plain_line_is_no_credential() {
    for bad in ["", "  ", "dummy\nsecond"] {
        assert_eq!(parse(bad), None);
    }
    assert_eq!(parse("offline-example\r\n").as_deref(), Some("offline-example"));
}

#[test]
fn a_mounted_credential_is_the_only_one_the_bridge_gets() {
    let environment = |credential: Option<&Credential>| {
        // As if the caller had set all of them.
        let set = [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_FOUNDRY",
            "CLAUDE_CODE_USE_VERTEX",
            "HARNESS_CLAUDE_API_KEY_MODE",
        ]
        .map(|name| (name.to_owned(), "from the caller".to_owned()));
        let command = super::bridge_command(Path::new("node"), Path::new("main.mjs"), Path::new("/"), &set, credential);
        assert!(command.get_args().all(|arg| arg == "main.mjs"), "a credential must not be on the command line");
        let set = command
            .get_envs()
            .filter_map(|(name, value)| Some((name.to_str()?.to_owned(), value?.to_str()?.to_owned())));
        set.collect::<std::collections::BTreeMap<_, _>>()
    };
    let only = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let api_key = environment(Some(&Credential::ApiKey("key".into())));
    assert_eq!(api_key, only(&[("ANTHROPIC_API_KEY", "key"), ("HARNESS_CLAUDE_API_KEY_MODE", "1")]));
    let login_token = environment(Some(&Credential::LoginToken("token".into())));
    let address = ("ANTHROPIC_BASE_URL", "from the caller");
    assert_eq!(login_token, only(&[address, ("CLAUDE_CODE_OAUTH_TOKEN", "token")]));
    assert_eq!(environment(None).len(), 10, "without one the caller decides");
}
