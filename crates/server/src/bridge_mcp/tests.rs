use super::*;
use harness_runtime::actor::{BoxFuture, ToolExecResult};

mod background_jobs;
mod calls;
mod catalogs;
mod hot_switch;

#[derive(Default)]
struct EchoToolRunner(Option<bool>);

impl ToolRunner for EchoToolRunner {
    fn readonly_tool_access(&self) -> Option<bool> {
        self.0
    }

    fn execute(
        &self,
        call_id: CallId,
        name: String,
        input: Value,
        _cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        Box::pin(async move {
            if name == "report_blocker" {
                return ToolExecResult::ok_readonly("ok")
                    .with_harness_note("report_blocker", input["summary"].as_str().unwrap());
            }
            if name == "report_safety_block" {
                return ToolExecResult::ok_readonly("ok")
                    .with_harness_note("report_safety_block", input["reason"].as_str().unwrap());
            }
            ToolExecResult {
                images: Vec::new(),
                output: json!({"call_id": call_id.as_str(), "tool": name, "input": input}).to_string(),
                is_error: false,
                applied_file_changes: 0,
                squash_requested: false,
                tracked_op_succeeded: false,
                preflight_status: None,
                slump_signal: None,
                slump_outcomes: Vec::new(),
                harness_notes: Vec::new(),
                closing_lines: Vec::new(),
                hot_files: Vec::new(),
                changes_noted: false,
            }
        })
    }
}

/// A tool call over HTTP, as a command line makes it: the status and the body of the answer.
pub(crate) async fn raw_post(addr: &str, token: &str, body_json: &str) -> (u16, String) {
    let req = format!(
        "POST /mcp/tool HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nX-Harness-Mcp-Token: {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_json}",
        body_json.len()
    );
    raw_http(addr, &req).await
}

async fn raw_http(addr: &str, req: &str) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status =
        head.lines().next().and_then(|l| l.split_whitespace().nth(1)).and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
    (status, body.to_owned())
}
