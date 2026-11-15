//! 最小守护进程入口；不打印秘密 / Minimal daemon entry point; never print secrets.
use harness_server::{
    auth::Allowlist,
    auth::{load_or_create_key, now_ms},
    Server,
};
use harness_store::{Store, StoreConfig};
use std::{error::Error, path::PathBuf};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("serve") {
        return Err("usage: harness serve [--port N] [--data-dir PATH] [--auth-dir PATH] [--host HOST:PORT] [--origin SCHEME://HOST:PORT]".into());
    }
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .ok_or("home unavailable")?;
    let mut port = 8787;
    let mut data = home.join(".harness/data");
    let mut auth_dir = home.join(".harness");
    let mut hosts = Vec::new();
    let mut origins = Vec::new();
    while let Some(arg) = args.next() {
        let value = args.next().ok_or("missing option value")?;
        match arg.as_str() {
            "--port" => port = value.parse()?,
            "--data-dir" => data = PathBuf::from(value),
            "--auth-dir" => auth_dir = PathBuf::from(value),
            "--host" => hosts.push(value),
            "--origin" => origins.push(value),
            _ => return Err("unknown option".into()),
        }
    }
    if port == 0 {
        return Err("serve requires a nonzero port".into());
    }
    hosts.push(format!("127.0.0.1:{port}"));
    origins.push(format!("http://127.0.0.1:{port}"));
    let store = Store::open(StoreConfig::new(data))?;
    let server = Server::new(store, Allowlist::new(hosts, origins)?)?;
    server
        .auth
        .bootstrap(&load_or_create_key(&auth_dir)?, now_ms())?;
    eprintln!("Harness listening on 127.0.0.1:{port}");
    server
        .serve(port, async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
