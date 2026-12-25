//! The brain side of the control channel: commands of the keeper on stdin, one JSON answer per line on stdout.
use harness_server::runtime_bridge::HotDetachError;
use serde_json::{json, Value};
use std::{io, sync::Arc, time::Duration};

pub(crate) fn frame(value: Value) -> io::Result<()> {
    use std::io::Write;
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{value}")?;
    stdout.flush()
}
pub(crate) type Commands = tokio::sync::mpsc::Receiver<Value>;
pub(crate) fn read_commands() -> Commands {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            let Ok(v) = serde_json::from_str(&line) else {
                break;
            };
            if tx.blocking_send(v).is_err() {
                break;
            }
        }
    });
    rx
}

pub(crate) fn reply(result: Result<(), String>) -> Value {
    match result {
        Ok(()) => json!({"ok":true}),
        Err(error) => json!({"ok":false,"error":error}),
    }
}
pub(crate) async fn serve_brain(
    server: harness_server::Server,
    runtime: Arc<harness_server::runtime_bridge::RuntimeService>,
    store: harness_store::Store,
    port: u16,
    sockets: Vec<std::net::SocketAddr>,
    manifest: Option<Vec<u8>>,
    mut commands: Commands,
) -> Result<(), Box<dyn std::error::Error>> {
    let ingress = harness_server::HotWriteGate::default();
    let server = server.with_hot_write_gate(ingress.clone());
    let needs_go = manifest.is_some();
    let (go, proceed) = tokio::sync::oneshot::channel::<()>();
    let (bound, listening) = tokio::sync::oneshot::channel::<()>();
    let (ready, serving) = tokio::sync::oneshot::channel::<()>();
    let r = runtime.clone();
    let writer = store.clone();
    let mut http = tokio::spawn(server.serve_lan_after_go(
        port,
        sockets,
        move |_| {
            let _ = bound.send(());
        },
        async move {
            proceed.await.map_err(io::Error::other)?;
            if let Some(bytes) = manifest {
                writer.activate_hot_writer();
                r.hot_attach_after_go(&bytes).await.map_err(io::Error::other)?;
            }
            Ok(())
        },
        move || {
            let _ = ready.send(());
        },
        std::future::pending(),
    ));
    tokio::select! {
        b=listening=>b?,
        result=&mut http=>{result??;return Err("server exited before bind".into())}
    }
    if needs_go {
        frame(json!({"ok":true,"phase":"ready"}))?;
        if commands.recv().await.as_ref().and_then(|x| x["op"].as_str()) != Some("go") {
            return Err("adopter stopped before GO".into());
        }
    }
    go.send(()).map_err(|_| "bound server exited")?;
    tokio::select! {
        x=serving=>x?,
        result=&mut http=>{result??;return Err("server exited before admission".into())}
    }
    frame(json!({"ok":true,"phase":"serving"}))?;
    while let Some(cmd) = tokio::select! {
        cmd = commands.recv() => cmd,
        result = &mut http => { result??; return Err("HTTP server exited".into()); }
    } {
        let id = cmd["deploy_id"].as_u64().ok_or("missing deployment id")?;
        let result = match cmd["op"].as_str() {
            Some("arm") => reply(runtime.hot_arm_session(cmd["session"].as_str().ok_or("missing session")?, id).await),
            Some("fence") => match runtime.hot_fence_manifest(id, &ingress).await {
                Ok(bytes) => json!({"ok":true,"manifest":String::from_utf8(bytes)?}),
                Err(e) => reply(Err(e)),
            },
            Some("abort") => {
                let result = runtime
                    .hot_abort(id, cmd["deployer"].as_str(), cmd["line"].as_str().unwrap_or("deployment not switched"))
                    .await;
                ingress.reopen();
                reply(result)
            }
            Some("resume_native") => {
                reply(runtime.hot_resume_native(id, cmd["deployer"].as_str(), cmd["line"].as_str()).await)
            }
            Some("detach") => {
                let bytes = cmd["manifest"].as_str().ok_or("missing handoff manifest")?.as_bytes();
                match runtime.hot_commit_detach(id, bytes).await {
                    Ok(()) => (),
                    // A keeper that does not know the marker restarts this release, as after any failure.
                    Err(HotDetachError::Refused(reason)) => {
                        frame(json!({"ok":false,"unchanged":true,"error":reason}))?;
                        continue;
                    }
                    Err(HotDetachError::Failed(reason)) => return Err(reason.into()),
                }
                // Never run cold teardown here: the continuing SDK query belongs
                // to the keeper. Close the writer before acknowledging, then exit
                // (which also closes HTTP, WS and all other process-owned handles).
                store.shutdown()?;
                frame(json!({"ok":true,"phase":"released"}))?;
                std::process::exit(0);
            }
            _ => return Err("unexpected active brain command".into()),
        };
        frame(result)?;
    }
    // Keeper gone/cold stop. Hot detach is the ONLY path that may skip cleanup.
    http.abort();
    runtime.shutdown_backends(Duration::from_secs(5)).await;
    Ok(())
}
