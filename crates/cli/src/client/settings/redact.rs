//! Masks secrets in the settings before they are shown. The server cannot do it: the settings page edits the same
//! answer and sends it back as a whole.

use serde_json::{Map, Value};

/// Strips the user and the query from a URL.
fn redact_url(raw: &str) -> String {
    let Some(scheme_pos) = raw.find("://") else {
        return raw.to_owned();
    };
    let scheme = &raw[..scheme_pos];
    if !scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        return raw.to_owned();
    }
    let after_scheme = &raw[scheme_pos + 3..];
    // Authority ends at first '/', '?', or '#'
    let auth_end = after_scheme.find(['/', '?', '#']).unwrap_or(after_scheme.len());
    let authority = &after_scheme[..auth_end];
    let stripped_authority = match authority.rfind('@') {
        Some(at_pos) => &authority[at_pos + 1..],
        None => authority,
    };
    let rest = &after_scheme[auth_end..];
    let rest_no_query = match rest.find('?') {
        Some(q_pos) => match rest[q_pos..].find('#') {
            Some(f_rel) => format!("{}{}", &rest[..q_pos], &rest[q_pos + f_rel..]),
            None => rest[..q_pos].to_owned(),
        },
        None => rest.to_owned(),
    };
    format!("{scheme}://{stripped_authority}{rest_no_query}")
}

fn is_secret_flag(flag: &str) -> bool {
    let f = flag.to_ascii_lowercase();
    matches!(
        f.as_str(),
        "--token"
            | "-t"
            | "--api-key"
            | "--apikey"
            | "--secret"
            | "--password"
            | "--passwd"
            | "--auth"
            | "--auth-token"
            | "--access-token"
            | "--bearer"
            | "--key"
            | "--client-secret"
    )
}

fn is_secret_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    ["token", "secret", "password", "passwd", "api_key", "api-key", "apikey", "authorization", "cookie"]
        .iter()
        .any(|part| n.contains(part))
}

fn looks_like_secret_value(val: &str) -> bool {
    let trimmed = val.trim();
    if trimmed.is_empty() || trimmed == "***" {
        return false;
    }
    // Common secret prefixes
    let lower = trimmed.to_ascii_lowercase();
    for prefix in [
        "sk-", "sk_", "ghp_", "gho_", "ghu_", "ghs_", "glpat-", "xoxb-", "xoxp-", "xoxa-", "aiza", "akia",
        "eyj", // JWT
    ] {
        if lower.starts_with(prefix) && trimmed.len() >= 16 {
            return true;
        }
    }
    // High-entropy long random token heuristic: >= 24 chars, no whitespace, no path separators,
    // contains both letters and digits (or hex/base64-like chars).
    if trimmed.len() >= 24
        && !trimmed.contains('/')
        && !trimmed.contains('\\')
        && !trimmed.contains(' ')
        && !trimmed.starts_with('@')
    {
        let has_alpha = trimmed.chars().any(|c| c.is_ascii_alphabetic());
        let has_digit = trimmed.chars().any(|c| c.is_ascii_digit());
        let all_token_chars =
            trimmed.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '='));
        if has_alpha && has_digit && all_token_chars {
            return true;
        }
    }
    false
}

fn redact_bearer_in_str(s: &str) -> Option<String> {
    let lower = s.to_ascii_lowercase();
    if let Some(idx) = lower.find("bearer ") {
        let prefix = &s[..idx + 7];
        return Some(format!("{prefix}***"));
    }
    None
}

fn redact_mcp_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut mask_next = false;
    for arg in args {
        if mask_next {
            out.push("***".into());
            mask_next = false;
            continue;
        }
        if is_secret_flag(arg) {
            out.push(arg.clone());
            mask_next = true;
            continue;
        }
        if let Some((flag, _val)) = arg.split_once('=') {
            // KEY=value and --x-token=value: the name decides, so that short secrets are masked too.
            if is_secret_flag(flag) || (!flag.contains("://") && is_secret_name(flag)) {
                out.push(format!("{flag}=***"));
                continue;
            }
        }
        if let Some((name, _)) = arg.split_once(':') {
            // An argument like the header "Authorization: Basic x".
            if !arg.contains("://") && is_secret_name(name) && redact_bearer_in_str(arg).is_none() {
                out.push(format!("{name}: ***"));
                continue;
            }
        }
        if let Some(masked) = redact_bearer_in_str(arg) {
            out.push(masked);
            continue;
        }
        if arg.contains("://") {
            out.push(redact_url(arg));
            continue;
        }
        if looks_like_secret_value(arg) {
            out.push("***".into());
            continue;
        }
        out.push(arg.clone());
    }
    out
}

fn is_url_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    k == "url" || k == "endpoint" || k.ends_with("_url") || k.ends_with("_endpoint")
}

fn is_secret_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    if k.ends_with("_env") || k == "key_id" || k == "suffix" || k.ends_with("_tokens") || k == "token_count" {
        return false;
    }
    matches!(
        k.as_str(),
        "api_key"
            | "apikey"
            | "secret"
            | "client_secret"
            | "private_key"
            | "password"
            | "passwd"
            | "token"
            | "access_token"
            | "refresh_token"
            | "id_token"
            | "auth_token"
            | "bearer_token"
    )
}

pub(super) fn sanitize_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                let sanitized = if is_secret_key(k) {
                    match v {
                        Value::String(s) if !s.is_empty() => Value::String("***".into()),
                        _ => v.clone(),
                    }
                } else if is_url_key(k) {
                    match v {
                        Value::String(s) => Value::String(redact_url(s)),
                        _ => sanitize_value(v),
                    }
                } else {
                    sanitize_value(v)
                };
                out.insert(k.clone(), sanitized);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sanitize_value).collect()),
        Value::String(s) if s.contains("://") => Value::String(redact_url(s)),
        _ => value.clone(),
    }
}

fn sanitize_mcp_server(server: &Value) -> Value {
    let Some(map) = server.as_object() else {
        return sanitize_value(server);
    };
    let mut out = Map::new();
    for (k, v) in map {
        let val = match k.as_str() {
            "env" | "headers" => {
                if let Some(obj) = v.as_object() {
                    let masked: Map<String, Value> =
                        obj.keys().map(|ek| (ek.clone(), Value::String("***".into()))).collect();
                    Value::Object(masked)
                } else {
                    sanitize_value(v)
                }
            }
            "args" => {
                if let Some(arr) = v.as_array() {
                    let strings: Vec<String> = arr.iter().map(|item| item.as_str().unwrap_or("").to_owned()).collect();
                    Value::Array(redact_mcp_args(&strings).into_iter().map(Value::String).collect())
                } else {
                    sanitize_value(v)
                }
            }
            "url" => match v.as_str() {
                Some(u) => Value::String(redact_url(u)),
                None => sanitize_value(v),
            },
            _ => sanitize_value(v),
        };
        out.insert(k.clone(), val);
    }
    Value::Object(out)
}

pub(super) fn sanitize_mcp(value: &Value) -> Value {
    let mut root = sanitize_value(value);
    if let Some(servers) = root.get_mut("config").and_then(|c| c.get_mut("servers")).and_then(Value::as_object_mut) {
        for (_, srv) in servers.iter_mut() {
            *srv = sanitize_mcp_server(srv);
        }
    }
    root
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn masks_short_named_secrets() {
        let args: Vec<String> =
            ["PGPASSWORD=hunter2", "Authorization: Basic abc", "--github-token=x", "C:/tools/a.exe", "LANG=C"]
                .iter()
                .map(|s| s.to_string())
                .collect();
        assert_eq!(
            redact_mcp_args(&args),
            ["PGPASSWORD=***", "Authorization: ***", "--github-token=***", "C:/tools/a.exe", "LANG=C"]
        );
    }

    #[test]
    fn url_redaction_strips_userinfo_and_query() {
        assert_eq!(
            redact_url("https://user:pass123@example.com:8443/sse?token=secret&foo=bar"),
            "https://example.com:8443/sse"
        );
        assert_eq!(
            redact_url("https://apikey@api.example.com/v1/mcp?key=abc#frag"),
            "https://api.example.com/v1/mcp#frag"
        );
        assert_eq!(redact_url("http://127.0.0.1:8787/rpc"), "http://127.0.0.1:8787/rpc");
        assert_eq!(redact_url("not-a-url"), "not-a-url");
    }

    #[test]
    fn mcp_args_redaction_masks_secrets_without_breaking_paths() {
        let args: Vec<String> = vec![
            "-y",
            "@modelcontextprotocol/server-filesystem",
            "/Users/alice/workspace",
            "--token",
            "my-secret-token",
            "--api-key=abc123456",
            "Authorization: Bearer supersecretvalue",
            "sk-1234567890abcdef1234567890",
            "https://u:p@mcp.example.com/path?auth=xyz",
            "aB3dE6gH9jK2mN5pQ8rS1tU4vW7x",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();

        let redacted = redact_mcp_args(&args);
        assert_eq!(redacted[0], "-y");
        assert_eq!(redacted[1], "@modelcontextprotocol/server-filesystem");
        assert_eq!(redacted[2], "/Users/alice/workspace");
        assert_eq!(redacted[3], "--token");
        assert_eq!(redacted[4], "***");
        assert_eq!(redacted[5], "--api-key=***");
        assert_eq!(redacted[6], "Authorization: Bearer ***");
        assert_eq!(redacted[7], "***");
        assert_eq!(redacted[8], "https://mcp.example.com/path");
        assert_eq!(redacted[9], "***");
    }

    #[test]
    fn sanitize_mcp_masks_env_headers_args_and_url() {
        let raw = json!({
            "config": {
                "servers": {
                    "demo": {
                        "enabled": true,
                        "command": "npx",
                        "url": "https://user:pw@demo.local/mcp?secret=1",
                        "args": ["--token", "t123", "--api-key=k456", "normal-arg"],
                        "env": {
                            "OPENAI_API_KEY": "sk-real-secret",
                            "DEBUG": "1"
                        },
                        "headers": {
                            "Authorization": "Bearer real-jwt",
                            "X-Custom": "secret-header"
                        }
                    }
                }
            },
            "runtime": {
                "servers": [],
                "tools": []
            }
        });
        let clean = sanitize_mcp(&raw);
        let srv = &clean["config"]["servers"]["demo"];
        assert_eq!(srv["url"], "https://demo.local/mcp");
        assert_eq!(srv["args"], json!(["--token", "***", "--api-key=***", "normal-arg"]));
        assert_eq!(srv["env"], json!({"OPENAI_API_KEY": "***", "DEBUG": "***"}));
        assert_eq!(srv["headers"], json!({"Authorization": "***", "X-Custom": "***"}));
    }

    #[test]
    fn sanitize_value_keeps_env_names_and_masks_keys() {
        let raw = json!({
            "api_key_env": "GEMINI_API_KEY",
            "api_key": "plain-secret",
            "base_url": "https://u:p@api.openai.com/v1?k=1",
            "max_output_tokens": 8192
        });
        let clean = sanitize_value(&raw);
        assert_eq!(clean["api_key_env"], "GEMINI_API_KEY");
        assert_eq!(clean["api_key"], "***");
        assert_eq!(clean["base_url"], "https://api.openai.com/v1");
        assert_eq!(clean["max_output_tokens"], 8192);
    }
}
