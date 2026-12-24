//! Live cache probe: append-only 3-step conversation, persistent vs max. Opt-in; reads ~/.codex/auth.json, never refreshes or writes.
use harness_providers::chatgpt::{native, *};
use serde_json::{json, Value};

fn long_prefix(salt: &str) -> String {
    let mut s = format!(
        "Probe {salt}. You are a terse assistant. Reference notes follow; ignore them and answer with one word.\n"
    );
    for i in 0..400 {
        s.push_str(&format!(
            "Note {i}: item {} of catalogue {salt} weighs {} grams and ships to bay {}.\n",
            i * 7 + 3,
            (i * 37) % 997,
            (i * 13) % 61
        ));
    }
    s
}
fn item_id(kind: &str, v: &Value) -> String {
    let h = blake3::hash(v.to_string().as_bytes()).to_hex();
    let h = h.as_str();
    format!("{kind}_{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}
struct Tok {
    access_token: String,
    account_id: String,
}
async fn step(
    client: &reqwest::Client,
    tok: &Tok,
    body: &Value,
    persistent: bool,
    affinity: Option<(&str, &str)>,
) -> Result<(Vec<Value>, u64, u64), String> {
    let mut rb = client
        .post(native::RESPONSES_URL)
        .bearer_auth(&tok.access_token)
        .header("chatgpt-account-id", &tok.account_id)
        .header("originator", "harness")
        .header("accept", "text/event-stream")
        .json(body);
    if persistent {
        rb = rb.header("x-openai-internal-codex-responses-lite", "true");
    }
    if let Some((s, c)) = affinity {
        rb = rb.header("session_id", s).header("conversation_id", c);
    }
    let mut resp = rb.send().await.map_err(|e| format!("send {e}"))?;
    if !resp.status().is_success() {
        let st = resp.status();
        let t = resp.text().await.unwrap_or_default();
        return Err(format!("http {st} {}", &t[..t.len().min(300)]));
    }
    let mut buf = String::new();
    while let Some(c) = resp.chunk().await.map_err(|e| format!("chunk {e}"))? {
        buf.push_str(&String::from_utf8_lossy(&c));
    }
    let (mut items, mut input, mut cached) = (vec![], 0, 0);
    for line in buf.lines() {
        let Some(d) = line.strip_prefix("data: ") else { continue };
        let Ok(v) = serde_json::from_str::<Value>(d) else { continue };
        match v["type"].as_str() {
            Some("response.output_item.done") => items.push(v["item"].clone()),
            Some("response.completed") => {
                input = v["response"]["usage"]["input_tokens"].as_u64().unwrap_or(0);
                cached = v["response"]["usage"]["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0);
            }
            Some("response.failed") | Some("error") => return Err(format!("stream error {}", &d[..d.len().min(300)])),
            _ => {}
        }
    }
    Ok((items, input, cached))
}
fn user(text: &str) -> Value {
    json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]})
}
/// `switch-*`: does a mid-session effort change keep the prefix, set at the top level or as an input item?
/// `fork-*`: does a child reusing the parent's prefix hit, with its own identity, the root's, or the root's
/// session under its own conversation?
async fn variants(client: &reqwest::Client, tok: &Tok, mode: &str, key: &str, sys: &str, tools: &Value) {
    let child = format!("{key}-subagent-1");
    let mut input = vec![json!({"type":"message","role":"developer","content":[{"type":"input_text","text":sys}]})];
    let plan: &[&str] = if mode.starts_with("switch-") {
        &["high", "high", "low", "low", "high", "high"]
    } else {
        &["high", "high", "high", "high"]
    };
    let mut current = plan[0];
    for (n, effort) in plan.iter().enumerate() {
        if mode == "switch-update" && *effort != current {
            input.push(json!({"type":"configuration_update","reasoning":{"effort":effort}}));
        }
        current = effort;
        input.push(user(&format!(
            "Step {}: what is {} * {}? Reply with the number only.",
            n + 1,
            137 + n * 11,
            291 + n * 7
        )));
        let top = if mode == "switch-update" { plan[0] } else { *effort };
        // The first two fork steps are the parent; the rest are its child.
        let (cache_key, session, conversation) = match mode {
            "fork-child" if n >= 2 => (child.as_str(), child.as_str(), child.as_str()),
            "fork-split" if n >= 2 => (key, key, child.as_str()),
            _ => (key, key, key),
        };
        let body = json!({"model":"gpt-6.3-astra","instructions":"","input":input,"tools":tools,"reasoning":{"effort":top,"summary":"auto"},"tool_choice":"auto","parallel_tool_calls":true,"include":["reasoning.encrypted_content"],"store":false,"stream":true,"prompt_cache_key":cache_key});
        match step(client, tok, &body, false, Some((session, conversation))).await {
            Ok((items, total, cached)) => {
                println!("{mode} step{} effort={effort} input={total} cached={cached}", n + 1);
                for i in items {
                    match i["type"].as_str() {
                        Some("reasoning") => input.push(i),
                        Some("message") => {
                            let t: String = i["content"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(|c| c["text"].as_str())
                                .collect();
                            input.push(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":t}]}));
                        }
                        _ => {}
                    }
                }
            }
            Err(e) => {
                println!("{mode} step{} ERROR {e}", n + 1);
                return;
            }
        }
    }
}
#[tokio::main(flavor = "current_thread")]
async fn main() {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).unwrap();
    let text = std::fs::read_to_string(std::path::PathBuf::from(home).join(".codex/auth.json")).expect("auth");
    let v: Value = serde_json::from_str(&text).expect("json");
    let access = v["tokens"]["access_token"].as_str().expect("access").to_owned();
    let claims = native::claims(&access).expect("claims");
    let tok = Tok {
        access_token: access,
        account_id: claims["https://api.openai.com/auth"]["chatgpt_account_id"].as_str().expect("acct").to_owned(),
    };
    assert!(claims["exp"].as_u64().unwrap() > auth::unix_now() + 60, "token expired");
    let client = native::client();
    let args: Vec<String> = std::env::args().collect();
    let mode = args[1].as_str(); // persistent | max | switch-top | switch-update | fork-child | fork-root | fork-split
    let affinity = args.get(2).map(|s| s == "aff").unwrap_or(false);
    let salt = format!("{mode}-{}-{}", affinity, auth::unix_now());
    let key = format!("probe-{salt}");
    let tools = json!([{"type":"function","name":"lookup","description":"lookup","parameters":{"type":"object","properties":{}}}]);
    let sys = long_prefix(&salt);
    if mode.starts_with("switch-") || mode.starts_with("fork-") {
        variants(&client, &tok, mode, &key, &sys, &tools).await;
        return;
    }
    let mut hist: Vec<Value> = vec![];
    for n in 1..=6 {
        hist.push(json!({"type":"message","role":"user","content":[{"type":"input_text","text":format!("Step {n}: reply with the word ok.")}]}));
        let body = if mode == "persistent" {
            let ns = json!([{"type":"namespace","name":"functions","description":"Minar session tools","tools":tools}]);
            let content = json!([{"type":"input_text","text":sys}]);
            let mut input = vec![
                json!({"type":"additional_tools","id":item_id("at",&ns),"role":"developer","tools":ns}),
                json!({"type":"message","id":item_id("msg",&content),"role":"developer","content":content}),
                json!({"type":"message","role":"developer","content":[{"type":"input_text","text":"<developer_instructions>Work persistently on the user's task within their scope. Verify meaningful results before finishing; stop when done or cancelled.</developer_instructions>"}]}),
            ];
            input.extend(hist.iter().cloned());
            input.push(json!({"type":"message","role":"developer","content":[{"type":"input_text","text":"The task deadline is 2030-01-01T00:00:00Z."}]}));
            json!({"model":"gpt-6.3-astra","input":input,"reasoning":{"effort":"disabled","context":"all_turns","summary":"auto"},"tool_choice":"auto","parallel_tool_calls":false,"include":["reasoning.encrypted_content"],"store":false,"stream":true,"prompt_cache_key":key})
        } else {
            {
                // Mirrors Minar since e9616a0: system prompt as the leading developer input item.
                let mut input =
                    vec![json!({"type":"message","role":"developer","content":[{"type":"input_text","text":sys}]})];
                input.extend(hist.iter().cloned());
                json!({"model":"gpt-6.3-astra","instructions":"","input":input,"tools":tools,"reasoning":{"effort":"max","summary":"auto"},"tool_choice":"auto","parallel_tool_calls":true,"include":["reasoning.encrypted_content"],"store":false,"stream":true,"prompt_cache_key":key})
            }
        };
        match step(&client, &tok, &body, mode == "persistent", affinity.then_some((key.as_str(), key.as_str()))).await {
            Ok((items, input, cached)) => {
                println!(
                    "{mode} aff={affinity} step{n} input={input} cached={cached} out_items={:?}",
                    items.iter().map(|i| i["type"].as_str().unwrap_or("?")).collect::<Vec<_>>()
                );
                for i in items {
                    match i["type"].as_str() {
                        Some("reasoning") => hist.push(i),
                        Some("message") => {
                            let t: String = i["content"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .filter_map(|c| c["text"].as_str())
                                .collect();
                            hist.push(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":t}]}));
                        }
                        _ => {}
                    }
                }
            }
            Err(e) => {
                println!("{mode} step{n} ERROR {e}");
                return;
            }
        }
    }
}
