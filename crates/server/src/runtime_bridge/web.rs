//! h.web_search and h.web_open: the public web, searched and read on the ChatGPT subscription.
//!
//! Neither asks for an approval: the backend fetches the pages, so nothing of this computer or its network is reached and
//! no cookies are sent. `enable_web_search` switches both off.
use super::*;
use harness_providers::chatgpt::session::{ChatGptSession, WebAnswer};
use harness_types::ProviderError;
use std::collections::HashSet;

/// Of the excerpt that comes with a result. The page itself has the rest.
const EXCERPT_CHARS: usize = 600;

fn invalid(tool: &str, message: impl std::fmt::Display) -> ToolsError {
    ToolsError::InvalidArgument(format!("{tool}: {message}"))
}

fn known_options(tool: &str, args: &Value, known: &[&str]) -> std::result::Result<(), ToolsError> {
    match args.as_object().and_then(|o| o.keys().find(|key| !known.contains(&key.as_str()))) {
        Some(key) => Err(invalid(tool, format!("unknown option '{key}'; options are {}", known.join(", ")))),
        None => Ok(()),
    }
}

fn text<'a>(tool: &str, args: &'a Value, key: &str) -> std::result::Result<Option<&'a str>, ToolsError> {
    match &args[key] {
        Value::Null => Ok(None),
        Value::String(text) if !text.trim().is_empty() => Ok(Some(text.trim())),
        _ => Err(invalid(tool, format!("'{key}' must be a non-empty string"))),
    }
}

fn number(tool: &str, args: &Value, key: &str) -> std::result::Result<Option<u64>, ToolsError> {
    match &args[key] {
        Value::Null => Ok(None),
        value => value.as_u64().map(Some).ok_or_else(|| invalid(tool, format!("'{key}' must be a whole number"))),
    }
}

fn search_commands(args: &Value) -> std::result::Result<Vec<Value>, ToolsError> {
    const TOOL: &str = "web_search";
    known_options(TOOL, args, &["query", "days", "domains"])?;
    let query = text(TOOL, args, "query")?.ok_or_else(|| invalid(TOOL, "'query' is required"))?;
    let mut search = json!({"q": query});
    if let Some(days) = number(TOOL, args, "days")? {
        search["recency"] = json!(days);
    }
    match &args["domains"] {
        Value::Null => (),
        Value::Array(domains) if domains.iter().all(Value::is_string) => search["domains"] = json!(domains),
        _ => return Err(invalid(TOOL, "'domains' must be an array of names such as 'docs.rs'")),
    }
    Ok(vec![json!({"search_query": [search]})])
}

fn open_commands(args: &Value) -> std::result::Result<Vec<Value>, ToolsError> {
    const TOOL: &str = "web_open";
    known_options(TOOL, args, &["url", "line", "find", "link"])?;
    let url = text(TOOL, args, "url")?
        .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
        .ok_or_else(|| invalid(TOOL, "'url' must be an http(s) address"))?;
    let (line, find, link) = (number(TOOL, args, "line")?, text(TOOL, args, "find")?, number(TOOL, args, "link")?);
    match (line, find, link) {
        (None, Some(pattern), None) => Ok(vec![json!({"find": [{"ref_id": url, "pattern": pattern}]})]),
        // A link is known by its number on a page that was opened before.
        (None, None, Some(link)) => {
            Ok(vec![json!({"open": [{"ref_id": url}]}), json!({"click": [{"ref_id": "turn0view0", "id": link}]})])
        }
        (line, None, None) => {
            let mut open = json!({"ref_id": url});
            if let Some(line) = line {
                open["lineno"] = json!(line);
            }
            Ok(vec![json!({"open": [open]})])
        }
        _ => Err(invalid(TOOL, "give only one of 'line', 'find' and 'link'")),
    }
}

/// The mark in front of the text of a source: `\u{e200}cite\u{e202}turn0search3\u{e201} [wordlim: 200] `.
fn source_marks() -> &'static regex::Regex {
    static MARKS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    MARKS.get_or_init(|| {
        regex::Regex::new("\u{e200}cite\u{e202}([^\u{e201}]*)\u{e201} ?(?:\\[wordlim: \\d+\\] ?)?")
            .expect("a constant pattern")
    })
}

/// The excerpt of every source, by its reference.
fn excerpts(text: &str) -> HashMap<&str, &str> {
    let marks: Vec<_> =
        source_marks().captures_iter(text).filter_map(|c| Some((c.get(0)?, c.get(1)?.as_str()))).collect();
    marks
        .iter()
        .enumerate()
        .map(|(i, (mark, reference))| {
            let end = marks.get(i + 1).map_or(text.len(), |(next, _)| next.start());
            let block = &text[mark.end()..end];
            // A line of dashes and the title of the next source follow.
            (*reference, block.split("\n--------------------").next().unwrap_or(block).trim())
        })
        .collect()
}

fn found(answer: &WebAnswer) -> Value {
    let excerpts = excerpts(&answer.text);
    let mut seen = HashSet::new();
    let results = answer.results.iter().filter(|result| result["url"].as_str().is_some_and(|url| seen.insert(url)));
    results
        .map(|result| {
            let excerpt = result["ref_id"].as_str().and_then(|reference| excerpts.get(reference).copied());
            let excerpt = excerpt.or(result["snippet"].as_str()).unwrap_or_default();
            let text: String = excerpt.chars().take(EXCERPT_CHARS).collect();
            json!({"title": result["title"], "url": result["url"], "text": text})
        })
        .collect()
}

pub(super) async fn call(
    name: &str,
    session: Option<&ChatGptSession>,
    args: &Value,
    cancel: &CancellationToken,
) -> std::result::Result<Value, ToolsError> {
    let search = name == "web_search";
    let commands = if search { search_commands(args)? } else { open_commands(args)? };
    let session = session.ok_or_else(|| {
        ToolsError::CapabilityUnsupported(format!("CAPABILITY_UNSUPPORTED: {name} is not available in this session"))
    })?;
    let answer = session.browse_web(&commands, cancel).await.map_err(|error| failure(name, error))?;
    Ok(if search { found(&answer) } else { json!(source_marks().replace_all(&answer.text, "")) })
}

fn failure(name: &str, error: ProviderError) -> ToolsError {
    let (code, message) = match error {
        ProviderError::Cancelled => return ToolsError::Cancelled(format!("CANCELLED: {name}")),
        ProviderError::RateLimited { message, .. } => ("WEB_QUOTA_EXHAUSTED", message),
        ProviderError::AuthRequired { message } => (
            "WEB_LOGIN_REQUIRED",
            format!("{message}. The user can sign in to ChatGPT in the settings; h.browser needs no account"),
        ),
        ProviderError::Protocol { message } => ("WEB_FAILED", source_marks().replace_all(&message, "").into_owned()),
        other => ("WEB_FAILED", other.to_string()),
    };
    ToolsError::RunCode { code: code.into(), message }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_search_gives_every_page_once_with_its_excerpt() {
        let line = "-".repeat(80);
        let text = format!(
            "One (https://a.example/)\n\u{e200}cite\u{e202}turn0search0\u{e201} [wordlim: 200] Published: today; first\n{line}\nTwo (https://b.example/)\n\u{e200}cite\u{e202}turn0search1\u{e201} [wordlim: 90] {}",
            "ü".repeat(EXCERPT_CHARS + 5)
        );
        let result = |n: usize, title: &str, url: &str| json!({"type": "text_result", "ref_id": format!("turn0search{n}"), "title": title, "url": url, "snippet": "short"});
        let results = vec![
            result(0, "One", "https://a.example/"),
            result(1, "Two", "https://b.example/"),
            result(2, "One again", "https://a.example/"),
            result(3, "Cut off", "https://c.example/"),
        ];
        assert_eq!(
            found(&WebAnswer { text, results }),
            json!([
                {"title": "One", "url": "https://a.example/", "text": "Published: today; first"},
                {"title": "Two", "url": "https://b.example/", "text": "ü".repeat(EXCERPT_CHARS)},
                {"title": "Cut off", "url": "https://c.example/", "text": "short"},
            ])
        );
    }

    #[test]
    fn arguments_become_commands_or_are_refused_before_a_request() {
        let page = "https://a.example/";
        for (args, commands) in [
            (json!({"url": page}), json!([{"open": [{"ref_id": page}]}])),
            (json!({"url": page, "line": 40}), json!([{"open": [{"ref_id": page, "lineno": 40}]}])),
            (json!({"url": page, "find": "x"}), json!([{"find": [{"ref_id": page, "pattern": "x"}]}])),
            (
                json!({"url": page, "link": 8}),
                json!([{"open": [{"ref_id": page}]}, {"click": [{"ref_id": "turn0view0", "id": 8}]}]),
            ),
        ] {
            assert_eq!(json!(open_commands(&args).unwrap()), commands, "{args}");
        }
        assert_eq!(
            json!(search_commands(&json!({"query": " rust ", "days": 7, "domains": ["docs.rs"]})).unwrap()),
            json!([{"search_query": [{"q": "rust", "recency": 7, "domains": ["docs.rs"]}]}])
        );
        for (args, why) in [
            (json!({"url": "file:///c:/x"}), "http(s)"),
            (json!({"url": page, "line": 1, "find": "x"}), "only one of"),
            (json!({"url": page, "page": 2}), "unknown option 'page'"),
        ] {
            let error = open_commands(&args).unwrap_err().to_string();
            assert!(error.contains(why), "{args}: {error}");
        }
        for (args, why) in [
            (json!({}), "'query' is required"),
            (json!({"query": "x", "domains": "docs.rs"}), "must be an array"),
            (json!({"query": "x", "days": "7"}), "whole number"),
        ] {
            let error = search_commands(&args).unwrap_err().to_string();
            assert!(error.contains(why), "{args}: {error}");
        }
    }

    #[test]
    fn a_page_that_cannot_be_read_says_why_without_marks() {
        let message =
            "Internal Error ()\n\u{e200}cite\u{e202}turn0view0\u{e201} [wordlim: 200] URL is not accessible".into();
        let error = failure("web_open", ProviderError::Protocol { message }).to_string();
        assert!(error.contains("Internal Error ()\nURL is not accessible"), "{error}");
    }
}
