//! 供应商目录、连通检测与模型能力 / Provider catalog, connectivity and model capabilities.
use std::{sync::Arc, time::Duration};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use crate::{RequestProvider, AnthropicConfig, AnthropicProvider, ResponsesConfig, ResponsesProvider, ChatCompletionsConfig, ChatCompletionsProvider, ChatCompletionsDialect};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub id: String,
    pub kind: String,
    pub base_url: String,
    pub api_key_env: String,
    #[serde(default)]
    pub models: Vec<String>,
}

/// 进程环境优先；Windows 同时读取当前用户环境，无需重开终端。
/// Prefer process environment; also read Windows user environment without restarting the terminal.
pub fn user_key(name: &str) -> Option<String> {
    if name.is_empty() { return None; }
    if let Ok(v) = std::env::var(name) { if !v.trim().is_empty() { return Some(v); } }
    #[cfg(windows)]
    {
        if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') { return None; }
        let out = std::process::Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", &format!("[Console]::Write([Environment]::GetEnvironmentVariable('{name}','User'))")]).output().ok()?;
        if out.status.success() { let v = String::from_utf8(out.stdout).ok()?; if !v.trim().is_empty() { return Some(v); } }
    }
    None
}

pub fn assemble(p: &ProviderConfig) -> Option<Arc<dyn RequestProvider>> {
    let key = user_key(&p.api_key_env)?;
    match p.kind.as_str() {
        "anthropic" => { let mut c=AnthropicConfig::default(); c.base_url=p.base_url.clone(); c.api_key=Some(key); Some(Arc::new(AnthropicProvider::new(c))) }
        "responses" => { let mut c=ResponsesConfig::default(); c.base_url=p.base_url.clone(); c.api_key=Some(key); Some(Arc::new(ResponsesProvider::new(c))) }
        "chat_completions" | "deepseek" => { let mut c=ChatCompletionsConfig::openai(); c.base_url=p.base_url.clone(); c.api_key=Some(key); if p.kind=="deepseek" {c.dialect=ChatCompletionsDialect::DeepSeek;} Some(Arc::new(ChatCompletionsProvider::new(c))) }
        _ => None,
    }
}

pub fn models_url(p: &ProviderConfig) -> String {
    let base=p.base_url.trim_end_matches('/');
    if p.kind=="deepseek" || base.ends_with("/v1") {format!("{base}/models")} else {format!("{base}/v1/models")}
}

fn cli(program: &str, args: &[&str]) -> Result<String,String> {
    let mut cmd = if cfg!(windows) {let mut c=std::process::Command::new("cmd.exe");c.args(["/D","/C",program]);c} else {std::process::Command::new(program)};
    let out=cmd.args(args).output().map_err(|_|format!("找不到 {program} CLI / CLI not installed"))?;
    if !out.status.success() { return Err(format!("{program} 未登录或命令失败，请运行 {program} {} / Login or CLI check failed",if program=="claude" {"auth login"} else {"login"})); }
    String::from_utf8(out.stdout).map_err(|_|"CLI 输出不是 UTF-8 / Invalid CLI output".into())
}

pub async fn inspect(p: &ProviderConfig) -> Value {
    let checked=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    let mut result=json!({"provider_id":p.id,"kind":p.kind,"base_url":p.base_url,"api_key_env":p.api_key_env,"models":p.models,"available":false,"connectivity":"unchecked","conversation_status":"unavailable","checked_at_ms":checked,"models_source":"fallback","models_error":null,"account":null,"key_set":false});
    if p.kind=="agy" || p.kind.starts_with("claude") {
        let agy=p.kind=="agy";
        let output=tokio::time::timeout(Duration::from_secs(12),tokio::task::spawn_blocking(move || if agy {cli("agy", &["models"])} else {cli("claude", &["auth","status"])})).await;
        match output {
            Ok(Ok(Ok(raw))) => {
                if agy {
                    let models:Vec<_>=raw.lines().filter_map(|l|l.split_whitespace().next()).filter(|m| m.starts_with("gemini-") || m.starts_with("claude-") || m.starts_with("gpt-")).map(str::to_owned).collect();
                    if models.is_empty() {result["reason"]=json!("AGY 未返回模型，请运行 agy login / No models; log in with agy login");return result;}
                    result["models"]=json!(models);result["models_source"]=json!("cli");
                    result["account"]=json!("CLI 已登录（账户未公开）/ CLI authenticated; account not exposed");
                } else {
                    let status:Value=serde_json::from_str(&raw).unwrap_or(Value::Null);
                    if status["loggedIn"]!=true {result["reason"]=json!("Claude 未登录，请运行 claude auth login / Claude not logged in");return result;}
                    result["account"]=status.get("email").cloned().unwrap_or(json!("Claude 订阅已登录 / Subscription authenticated"));
                    result["models_source"]=json!("verified_builtin");
                }
                result["available"]=json!(true);result["connectivity"]=json!("reachable");result["conversation_status"]=json!("ready");result["key_set"]=json!(true);result["reason"]=json!("已登录 / Authenticated");
            }
            Ok(Ok(Err(reason))) => result["reason"]=json!(reason),
            _ => result["reason"]=json!("CLI 检测超时，请检查安装和登录 / CLI check timed out; check installation and login"),
        }
        return result;
    }
    let Some(key)=user_key(&p.api_key_env) else {result["reason"]=json!(format!("缺密钥：请导入或设置 {} / Missing key environment variable",p.api_key_env)); return result;};
    result["key_set"]=json!(true);
    let client=match reqwest::Client::builder().timeout(Duration::from_secs(12)).redirect(reqwest::redirect::Policy::none()).build() {Ok(c)=>c,Err(_)=>return result};
    let mut request=client.get(models_url(p));
    if p.kind=="anthropic" { request=request.header("x-api-key",&key).header("anthropic-version","2023-06-01"); } else {request=request.bearer_auth(&key);}
    match request.send().await {
        Ok(response) => {
            result["connectivity"]=json!("reachable");
            let status=response.status();
            let body=response.text().await.unwrap_or_default();
            if status.is_success() {
                result["available"]=json!(true);result["conversation_status"]=json!("unverified");result["reason"]=json!("可连通，对话权限未验证（首次真实对话后更新）/ Reachable; conversation permission unverified until an actual turn");
                let v:Value=serde_json::from_str(&body).unwrap_or(Value::Null);
                let models:Vec<_>=v["data"].as_array().into_iter().flatten().filter_map(|m|m["id"].as_str()).map(str::to_owned).collect();
                if models.is_empty(){result["models_error"]=json!("模型列表为空或格式不支持 / Empty or unsupported model list");}else{result["models"]=json!(models);result["models_source"]=json!("api");}
            } else {
                let summary:String=body.replace(&key,"[REDACTED]").chars().take(400).collect();
                result["reason"]=json!(format!("连通检测失败（{}），请检查地址、密钥或上游状态 / Check URL, key and upstream",status.as_u16()));
                result["models_error"]=json!(summary);
            }
        }
        Err(e) => {result["connectivity"]=json!("unreachable");result["reason"]=json!(if p.id=="workbuddy" {"不可用：workbuddy 桥接未启动 / Unavailable: workbuddy bridge is not running"} else if e.is_timeout(){"连接超时，请启动本地桥接或检查网络 / Timeout; start local bridge or check network"}else{"连接失败，请启动本地桥接或检查地址 / Connection failed; check bridge and URL"});result["models_error"]=json!("未取得模型列表 / Model discovery failed");}
    }
    result
}

/// AGY 仅从系列与思考推导实际 ID / Derive AGY wire IDs only from family and thinking.
pub fn agy_model(model:&str,thinking:harness_types::ThinkingLevel)->String {
    let base=model.rsplit_once('-').filter(|(_,s)|matches!(*s,"off"|"low"|"medium"|"high"|"xhigh")).map(|(b,_)|b).unwrap_or(model);
    let effort=serde_json::to_value(thinking).unwrap_or_default();format!("{base}-{}",effort.as_str().unwrap_or("high"))
}

#[cfg(test)] mod tests {
 #[tokio::test] async fn native_discovery_fetches_models_and_reports_missing_key(){
    use std::io::{Read,Write};
    let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();let addr=listener.local_addr().unwrap();
    let worker=std::thread::spawn(move||{let(mut s,_)=listener.accept().unwrap();let mut buf=[0;8192];let n=s.read(&mut buf).unwrap();let request=String::from_utf8_lossy(&buf[..n]);assert!(request.starts_with("GET /v1/models "));let body=r#"{"data":[{"id":"fixture-flash"}]}"#;write!(s,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();});
    let mut p=ProviderConfig{id:"fixture".into(),kind:"chat_completions".into(),base_url:format!("http://{addr}"),api_key_env:"PATH".into(),models:vec![]};
    let ready=inspect(&p).await;worker.join().unwrap();assert_eq!(ready["available"],true);assert_eq!(ready["models"][0],"fixture-flash");assert_eq!(ready["models_source"],"api");
    p.api_key_env="HARNESS_MISSING_FIXTURE_W16D".into();let missing=inspect(&p).await;assert_eq!(missing["available"],false);assert!(missing["reason"].as_str().unwrap().contains("HARNESS_MISSING_FIXTURE_W16D"));
 }

 use super::*;
 #[tokio::test]
 async fn r2_workbuddy_unlistening_bridge_has_specific_reason() {
    let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();let port=listener.local_addr().unwrap().port();drop(listener);
    let p=ProviderConfig{id:"workbuddy".into(),kind:"chat_completions".into(),base_url:format!("http://127.0.0.1:{port}/v1"),api_key_env:"PATH".into(),models:vec!["deepseek-v4.1-flash".into()]};
    let status=inspect(&p).await;
    assert_eq!(status["available"],false);assert!(status["reason"].as_str().unwrap().contains("不可用：workbuddy 桥接未启动"));
 }
 #[test] fn discovery_paths_and_agy_single_source(){let mut p=ProviderConfig{id:"x".into(),kind:"responses".into(),base_url:"https://example.test/provider/v1/".into(),api_key_env:"X".into(),models:vec![]};assert_eq!(models_url(&p),"https://example.test/provider/v1/models");p.kind="deepseek".into();p.base_url="https://api.deepseek.com".into();assert_eq!(models_url(&p),"https://api.deepseek.com/models");assert_eq!(agy_model("gemini-4-hydrogen-medium",harness_types::ThinkingLevel::High),"gemini-4-hydrogen-high");}
}
