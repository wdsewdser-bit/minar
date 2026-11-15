//! Harness CLI 入口（W11 装配）/ Harness CLI entrypoint (W11).

use std::{error::Error, path::PathBuf, sync::Arc};

use harness_cli::config::AppConfig;
use harness_server::{
    auth::{load_or_create_key, now_ms, Allowlist},
    runtime_bridge::RuntimeService,
    Server,
};
use harness_store::{Store, StoreConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("serve") {
        return Err("usage: harness serve [--port N] [--data-dir PATH] [--auth-dir PATH] [--config PATH] [--web-dist PATH] [--host HOST:PORT] [--origin SCHEME://HOST:PORT]".into());
    }
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .ok_or("home unavailable")?;
    let mut port = 8787;
    let mut data = home.join(".harness/data");
    let mut auth_dir = home.join(".harness");
    let mut config_path: Option<PathBuf> = None;
    let mut web_dist_override: Option<PathBuf> = None;
    let mut hosts = Vec::new();
    let mut origins = Vec::new();
    while let Some(arg) = args.next() {
        let value = args.next().ok_or("missing option value")?;
        match arg.as_str() {
            "--port" => port = value.parse()?,
            "--data-dir" => data = PathBuf::from(value),
            "--auth-dir" => auth_dir = PathBuf::from(value),
            "--config" => config_path = Some(PathBuf::from(value)),
            "--web-dist" => web_dist_override = Some(PathBuf::from(value)),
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

    let cfg = AppConfig::load(config_path.as_deref(), &auth_dir)?;
    let web_dist = web_dist_override
        .or_else(|| cfg.web_dist.clone())
        .unwrap_or_else(|| PathBuf::from("web/dist"));
    if !web_dist.join("index.html").is_file() {
        eprintln!(
            "Warning: web/dist not found at {}; serving built-in fallback page (build web/ to enable UI).",
            web_dist.display()
        );
    }

    let store = Store::open(StoreConfig::new(data))?;
    let mut server = Server::new(store.clone(), Allowlist::new(hosts, origins)?)?;
    let registry = cfg.build_registry(server.dispatcher.clone());
    if let Some(agy) = registry.agy_bridge() {
        let _ = agy.cleanup_stale_agents();
    }
    let runtime = Arc::new(RuntimeService::new(
        store,
        server.dispatcher.clone(),
        registry,
        cfg.to_tier_bindings(),
    )?);
    server = server.with_runtime(runtime).with_web_dist(web_dist);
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
