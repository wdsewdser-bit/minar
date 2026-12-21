//! Keeper-owned native HTTP SSE streams and AGY gateway generations.
//! The keeper holds upstream HTTP connections and raw byte buffers across brain hot-switches;
//! brains open, attach, fence, resume, and cancel streams over local keeper IPC.

use crate::{hot, hot_ipc};
use harness_providers::{
    agy_gateway_sidecar::KeeperAgyGatewayPool,
    keeper_http::{
        HttpStreamHub, KeeperAgyGatewayClient, KeeperAgyGatewayInfo, KeeperHttpClient,
        KeeperHttpFrame, KeeperHttpOpen,
    },
    BoxFuture,
};
use harness_types::ProviderError;
use serde_json::{json, Value};
use std::{io, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::mpsc,
};

const AGY_GATEWAY_IPC_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Clone)]
pub(crate) struct HttpBroker {
    hub: Arc<HttpStreamHub>,
    agy_gateways: Arc<KeeperAgyGatewayPool>,
}

impl Default for HttpBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpBroker {
    pub(crate) fn new() -> Self {
        let agy_gateways = Arc::new(KeeperAgyGatewayPool::new());
        let hub = Arc::new(HttpStreamHub::new(Some(agy_gateways.gen_ref_hooks())));
        Self { hub, agy_gateways }
    }

    pub(crate) async fn stop_all(&self) {
        self.hub.cancel_all();
        self.agy_gateways.shutdown(Duration::from_secs(2)).await;
    }

    pub(crate) fn cancel_all_streams(&self) {
        self.hub.cancel_all();
    }

    pub(crate) async fn serve(
        &self,
        msg: Value,
        mut link: BufReader<hot_ipc::Stream>,
    ) -> io::Result<()> {
        let op = msg["op"].as_str().unwrap_or("");
        match op {
            "http_open" => {
                let req: KeeperHttpOpen = match serde_json::from_value(msg["req"].clone()) {
                    Ok(r) => r,
                    Err(e) => {
                        return write_json(
                            &mut link,
                            json!({"ok":false,"error":format!("invalid http_open: {e}")}),
                        )
                        .await;
                    }
                };
                let stream_id = self.hub.open_stream(req);
                write_json(&mut link, json!({"ok":true,"stream_id":stream_id})).await
            }
            "http_reopen" => {
                let Some(prev) = msg["prev_stream_id"].as_str() else {
                    return write_json(
                        &mut link,
                        json!({"ok":false,"error":"missing prev_stream_id"}),
                    )
                    .await;
                };
                let resp = match self.hub.reopen_stream(prev) {
                    Ok(stream_id) => json!({"ok":true,"stream_id":stream_id}),
                    Err(e) => json!({"ok":false,"error":e.to_string()}),
                };
                write_json(&mut link, resp).await
            }
            "http_fence" => {
                let (Some(stream_id), Some(deploy_id)) =
                    (msg["stream_id"].as_str(), msg["deploy_id"].as_u64())
                else {
                    return write_json(
                        &mut link,
                        json!({"ok":false,"error":"missing stream_id or deploy_id"}),
                    )
                    .await;
                };
                let resp = match self.hub.fence_stream(stream_id, deploy_id) {
                    Ok(fenced) => json!({"ok":true,"fenced":fenced}),
                    Err(e) => json!({"ok":false,"error":e.to_string()}),
                };
                write_json(&mut link, resp).await
            }
            "http_resume" => {
                let (Some(stream_id), Some(deploy_id)) =
                    (msg["stream_id"].as_str(), msg["deploy_id"].as_u64())
                else {
                    return write_json(
                        &mut link,
                        json!({"ok":false,"error":"missing stream_id or deploy_id"}),
                    )
                    .await;
                };
                self.hub.resume_stream(stream_id, deploy_id);
                write_json(&mut link, json!({"ok":true})).await
            }
            "http_cancel" => {
                let Some(stream_id) = msg["stream_id"].as_str() else {
                    return write_json(&mut link, json!({"ok":false,"error":"missing stream_id"}))
                        .await;
                };
                self.hub.cancel_stream(stream_id);
                write_json(&mut link, json!({"ok":true})).await
            }
            "http_attach" => {
                let (Some(stream_id), Some(from_offset)) =
                    (msg["stream_id"].as_str(), msg["from_offset"].as_u64())
                else {
                    return write_json(
                        &mut link,
                        json!({"ok":false,"error":"missing stream_id or from_offset"}),
                    )
                    .await;
                };
                let mut rx = match self.hub.attach_stream(stream_id, from_offset) {
                    Ok(rx) => rx,
                    Err(e) => {
                        return write_json(&mut link, json!({"ok":false,"error":e.to_string()}))
                            .await;
                    }
                };
                write_json(&mut link, json!({"ok":true})).await?;
                let writer = link.get_mut();
                while let Some(frame) = rx.recv().await {
                    let mut line = serde_json::to_vec(&frame).map_err(io::Error::other)?;
                    line.push(b'\n');
                    if writer.write_all(&line).await.is_err() || writer.flush().await.is_err() {
                        break;
                    }
                }
                Ok(())
            }
            "agy_gateway_ensure" => {
                let Some(dir) = msg["gateway_dir"].as_str() else {
                    return write_json(
                        &mut link,
                        json!({"ok":false,"error":"missing gateway_dir"}),
                    )
                    .await;
                };
                let preferred_port = msg["preferred_port"]
                    .as_u64()
                    .and_then(|p| u16::try_from(p).ok());
                let resp = match self
                    .agy_gateways
                    .ensure_gateway(PathBuf::from(dir), preferred_port)
                    .await
                {
                    Ok(info) => json!({"ok":true,"info":info}),
                    Err(e) => json!({"ok":false,"error":e.to_string()}),
                };
                write_json(&mut link, resp).await
            }
            _ => {
                write_json(
                    &mut link,
                    json!({"ok":false,"error":format!("unknown http op: {op}")}),
                )
                .await
            }
        }
    }
}

async fn write_json(link: &mut BufReader<hot_ipc::Stream>, value: Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(&value).map_err(io::Error::other)?;
    bytes.push(b'\n');
    link.get_mut().write_all(&bytes).await?;
    link.get_mut().flush().await
}

fn ipc_err(context: &str, err: io::Error) -> ProviderError {
    ProviderError::Transport {
        message: format!("keeper {context}: {err}"),
        retryable: false,
    }
}

#[derive(Clone)]
pub(crate) struct HttpClient(pub(crate) String);

impl KeeperHttpClient for HttpClient {
    fn open(&self, req: KeeperHttpOpen) -> BoxFuture<Result<String, ProviderError>> {
        let endpoint = self.0.clone();
        Box::pin(async move {
            let reply = hot::request(&endpoint, &json!({"op":"http_open","req":req}))
                .await
                .map_err(|e| ipc_err("http_open", e))?;
            reply["stream_id"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| ProviderError::Protocol {
                    message: "keeper http_open reply missing stream_id".to_owned(),
                })
        })
    }

    fn reopen(&self, prev_stream_id: String) -> BoxFuture<Result<String, ProviderError>> {
        let endpoint = self.0.clone();
        Box::pin(async move {
            let reply = hot::request(
                &endpoint,
                &json!({"op":"http_reopen","prev_stream_id":prev_stream_id}),
            )
            .await
            .map_err(|e| ipc_err("http_reopen", e))?;
            reply["stream_id"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| ProviderError::Protocol {
                    message: "keeper http_reopen reply missing stream_id".to_owned(),
                })
        })
    }

    fn attach(
        &self,
        stream_id: String,
        from_offset: u64,
    ) -> BoxFuture<Result<mpsc::Receiver<KeeperHttpFrame>, ProviderError>> {
        let endpoint = self.0.clone();
        Box::pin(async move {
            let cmd = json!({"op":"http_attach","stream_id":stream_id,"from_offset":from_offset});
            let mut link = tokio::time::timeout(Duration::from_secs(20), async {
                let mut link = BufReader::new(hot_ipc::connect(&endpoint).await?);
                let mut bytes = serde_json::to_vec(&cmd).map_err(io::Error::other)?;
                bytes.push(b'\n');
                link.get_mut().write_all(&bytes).await?;
                link.get_mut().flush().await?;
                let mut line = String::new();
                link.read_line(&mut line).await?;
                let reply: Value = serde_json::from_str(&line).map_err(io::Error::other)?;
                if reply["ok"] != true {
                    return Err(io::Error::other(
                        reply["error"]
                            .as_str()
                            .unwrap_or("keeper rejected http_attach"),
                    ));
                }
                Ok::<_, io::Error>(link)
            })
            .await
            .map_err(|_| ProviderError::Transport {
                message: "keeper http_attach response deadline".to_owned(),
                retryable: false,
            })?
            .map_err(|e| ipc_err("http_attach", e))?;

            let (tx, rx) = mpsc::channel::<KeeperHttpFrame>(256);
            tokio::spawn(async move {
                let mut line = String::new();
                loop {
                    line.clear();
                    match link.read_line(&mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let Ok(frame) = serde_json::from_str::<KeeperHttpFrame>(&line) else {
                                break;
                            };
                            if tx.send(frame).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
            Ok(rx)
        })
    }

    fn fence(&self, stream_id: String, deploy_id: u64) -> BoxFuture<Result<bool, ProviderError>> {
        let endpoint = self.0.clone();
        Box::pin(async move {
            let reply = hot::request(
                &endpoint,
                &json!({"op":"http_fence","stream_id":stream_id,"deploy_id":deploy_id}),
            )
            .await
            .map_err(|e| ipc_err("http_fence", e))?;
            Ok(reply["fenced"] == true)
        })
    }

    fn resume(&self, stream_id: String, deploy_id: u64) -> BoxFuture<Result<(), ProviderError>> {
        let endpoint = self.0.clone();
        Box::pin(async move {
            hot::request(
                &endpoint,
                &json!({"op":"http_resume","stream_id":stream_id,"deploy_id":deploy_id}),
            )
            .await
            .map_err(|e| ipc_err("http_resume", e))?;
            Ok(())
        })
    }

    fn cancel(&self, stream_id: String) -> BoxFuture<Result<(), ProviderError>> {
        let endpoint = self.0.clone();
        Box::pin(async move {
            hot::request(&endpoint, &json!({"op":"http_cancel","stream_id":stream_id}))
                .await
                .map_err(|e| ipc_err("http_cancel", e))?;
            Ok(())
        })
    }
}

#[derive(Clone)]
pub(crate) struct AgyGatewayClient(pub(crate) String);

impl KeeperAgyGatewayClient for AgyGatewayClient {
    fn ensure_gateway(
        &self,
        gateway_dir: PathBuf,
        preferred_port: Option<u16>,
    ) -> BoxFuture<Result<KeeperAgyGatewayInfo, ProviderError>> {
        let endpoint = self.0.clone();
        Box::pin(async move {
            let cmd = json!({
                "op": "agy_gateway_ensure",
                "gateway_dir": gateway_dir.to_string_lossy(),
                "preferred_port": preferred_port,
            });
            let reply = tokio::time::timeout(
                AGY_GATEWAY_IPC_TIMEOUT,
                hot::request_inner(&endpoint, &cmd),
            )
            .await
            .map_err(|_| ProviderError::Transport {
                message: "keeper agy_gateway_ensure response deadline".to_owned(),
                retryable: false,
            })?
            .map_err(|e| ipc_err("agy_gateway_ensure", e))?;
            serde_json::from_value::<KeeperAgyGatewayInfo>(reply["info"].clone()).map_err(|e| {
                ProviderError::Protocol {
                    message: format!("invalid keeper agy_gateway_ensure info: {e}"),
                }
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use harness_providers::keeper_http::{
        open_keeper_model_stream, resume_keeper_model_stream, NativeDecoderSpec,
        NativeStreamContext, NativeStreamHandoff, NativeStreamTracker,
    };
    use harness_providers::stream::{HttpRequestSpec, HttpTimeoutConfig, RetryPolicy};
    use harness_types::ModelEvent;
    use tokio::io::AsyncReadExt;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn ipc_end_to_end_mid_stream_fence_and_new_brain_resume() {
        // Real loopback HTTP/1.1 SSE upstream server controlled by a channel.
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind tcp");
        let addr = tcp.local_addr().unwrap();
        let (send_second_tx, send_second_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let (mut sock, _) = tcp.accept().await.expect("accept");
            let mut req_buf = [0u8; 2048];
            let _ = sock.read(&mut req_buf).await;
            let part1 = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hello \"}]}}]}\n\n";
            let part2 = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"world\"}]},\"finishReason\":\"STOP\"}]}\n\n";
            let header = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
            sock.write_all(header.as_bytes()).await.unwrap();
            let c1 = format!("{:x}\r\n{}\r\n", part1.len(), part1);
            sock.write_all(c1.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
            let _ = send_second_rx.await;
            let c2 = format!("{:x}\r\n{}\r\n0\r\n\r\n", part2.len(), part2);
            sock.write_all(c2.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
        });

        let endpoint = if cfg!(windows) {
            format!(
                r"\\.\pipe\harness-http-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            )
        } else {
            std::env::temp_dir()
                .join(format!(
                    "harness-http-test-{}-{}.sock",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos()
                ))
                .to_string_lossy()
                .into_owned()
        };

        let broker = HttpBroker::new();
        let mut listener = hot_ipc::bind(&endpoint).expect("bind ipc");
        let server_broker = broker.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok(stream) = listener.accept().await else { break };
                let b = server_broker.clone();
                tokio::spawn(async move {
                    let mut link = BufReader::new(stream);
                    let mut line = String::new();
                    if link.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    if let Ok(msg) = serde_json::from_str::<Value>(&line) {
                        let _ = b.serve(msg, link).await;
                    }
                });
            }
        });

        // Old brain opens keeper-hosted Gemini SSE stream over IPC.
        let old_client: Arc<dyn KeeperHttpClient> = Arc::new(HttpClient(endpoint.clone()));
        let old_tracker = Arc::new(NativeStreamTracker::new());
        let mut old_stream = open_keeper_model_stream(
            NativeStreamContext {
                session_id: "ses_test".into(),
                run_id: "run_test".into(),
                client: Arc::clone(&old_client),
                tracker: Arc::clone(&old_tracker),
                agy_gen_id: None,
            },
            HttpRequestSpec {
                url: format!("http://{addr}/v1beta/models/gemini:streamGenerateContent?alt=sse"),
                headers: vec![],
                body: b"{}".as_slice().into(),
            },
            HttpTimeoutConfig::default(),
            Duration::from_secs(30),
            RetryPolicy::default(),
            Duration::from_secs(200),
            NativeDecoderSpec::GeminiNative {
                quota_bucket_id: "gemini".into(),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect("open old stream");

        // Receive first text delta on old brain.
        let mut text = String::new();
        while let Some(ev) = old_stream.next().await {
            if let ModelEvent::TextDelta { text: t } = ev.expect("old ev") {
                text.push_str(&t);
                break;
            }
        }
        assert_eq!(text, "hello ");

        // Hot-deploy fences the stream mid-response.
        assert!(old_tracker.fence_session("ses_test", 77).await.expect("fence"));
        let fence_ev = old_stream.next().await.expect("fence ev").expect("ok fence");
        let handoff: NativeStreamHandoff = match fence_ev {
            ModelEvent::NativeItemCaptured { item } => {
                assert_eq!(item.backend, "native-keeper");
                assert_eq!(item.kind, "keeper_fence");
                assert_eq!(item.payload["deploy_id"], 77);
                serde_json::from_value(item.payload["native"].clone()).expect("handoff")
            }
            other => panic!("expected keeper_fence, got {other:?}"),
        };

        // Old brain preserves stream and detaches (drops its stream without cancelling upstream).
        assert!(old_tracker.preserve_session("ses_test"));
        drop(old_stream);

        // Upstream delivers second half + EOF while NO brain is attached!
        let _ = send_second_tx.send(());
        tokio::time::sleep(Duration::from_millis(50)).await;

        // New brain attaches on keeper (atomically superseding old attachment and clearing fence).
        let new_client: Arc<dyn KeeperHttpClient> = Arc::new(HttpClient(endpoint.clone()));
        let new_tracker = Arc::new(NativeStreamTracker::new());
        let mut new_stream = resume_keeper_model_stream(
            NativeStreamContext {
                session_id: "ses_test".into(),
                run_id: "run_test".into(),
                client: new_client,
                tracker: new_tracker,
                agy_gen_id: None,
            },
            handoff,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("resume stream");

        let mut finished = false;
        while let Some(ev) = new_stream.next().await {
            match ev.expect("new ev") {
                ModelEvent::TextDelta { text: t } => text.push_str(&t),
                ModelEvent::Finished { .. } => finished = true,
                _ => {}
            }
        }
        assert_eq!(text, "hello world");
        assert!(finished);

        server.abort();
        broker.stop_all().await;
    }
}
