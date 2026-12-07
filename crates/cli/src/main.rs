//! Harness CLI 入口（W11 装配 + W16a 局域网入口）/ Harness CLI entrypoint (W11 wiring + W16a LAN ingress).

mod hot;
mod hot_bridge;
mod hot_ipc;
mod hot_process;
mod hot_switch;

use std::{error::Error, net::SocketAddr, path::PathBuf, sync::Arc};

use harness_cli::config::{resolve_lan_addresses, AppConfig};
use harness_server::{
    auth::{load_or_create_key, now_ms, Allowlist},
    lan,
    runtime_bridge::RuntimeService,
    Server,
};
use harness_store::{Store, StoreConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let command = args.next();
    if command.as_deref() == Some("keeper") {
        return hot::entry(args.collect()).await;
    }
    if command.as_deref() != Some("serve") {
        let code = harness_cli::client::entry(command, args.collect()).await;
        std::process::exit(code);
    }
    let home = harness_cli::paths::harness_home()?;
    let mut port = harness_cli::paths::default_port()?;
    let mut data = home.join("data");
    let mut auth_dir = home;
    let mut config_path: Option<PathBuf> = None;
    let mut keeper_ipc = None;
    let mut web_dist_override: Option<PathBuf> = None;
    let mut hosts = Vec::new();
    let mut origins = Vec::new();
    let mut lan_enabled = false;
    let mut no_open = false;
    let mut save_lan = false;
    let mut lan_overrides: Vec<String> = Vec::new();
    while let Some(arg) = args.next() {
        if arg == "--help" || arg == "-h" {
            println!("Usage: harness serve [--port PORT] [--data-dir DIR] [--auth-dir DIR] [--config FILE] [--keeper-ipc LOCAL-ENDPOINT] [--web-dist DIR] [--host HOST] [--origin ORIGIN] [--lan] [--lan-address IP] [--save-lan] [--no-open]");
            return Ok(());
        }
        // 布尔开关不带值 / Boolean switches take no value.
        if arg == "--lan" {
            lan_enabled = true;
            continue;
        }
        if arg == "--no-open" { no_open = true; continue; }
        if arg == "--save-lan" { save_lan = true; continue; }
        let value = args.next().ok_or("missing option value")?;
        match arg.as_str() {
            "--port" => port = value.parse()?,
            "--data-dir" => data = PathBuf::from(value),
            "--auth-dir" => auth_dir = PathBuf::from(value),
            "--config" => config_path = Some(PathBuf::from(value)),
            "--web-dist" => web_dist_override = Some(PathBuf::from(value)),
            "--keeper-ipc" => keeper_ipc = Some(value),
            "--host" => hosts.push(value),
            "--origin" => origins.push(value),
            "--lan-address" => lan_overrides.push(value),
            _ => return Err("unknown option".into()),
        }
    }
    if port == 0 {
        return Err("serve requires a nonzero port".into());
    }
    Allowlist::add_loopback(port, &mut hosts, &mut origins);

    let cfg = AppConfig::load(config_path.as_deref(), &auth_dir)?;
    let effective_config=config_path.clone().unwrap_or_else(||auth_dir.join("config.json"));
    if !effective_config.is_file(){std::fs::create_dir_all(&auth_dir)?;let mut value=serde_json::to_value(&cfg)?;value["schema_version"]=serde_json::json!(AppConfig::CURRENT_SCHEMA_VERSION);std::fs::write(&effective_config,serde_json::to_string_pretty(&value)?)?;}
    // 局域网地址必须显式登记进精确 Host/Origin 白名单 / LAN addresses join the exact Host/Origin allowlist.
    let lan_ips = resolve_lan_addresses(&cfg.lan, lan_enabled, &lan_overrides)?;
    for ip in &lan_ips {
        hosts.push(lan::host_for(*ip, port));
        origins.push(lan::origin_for(*ip, port));
    }
    if save_lan {
        AppConfig::save_lan(config_path.as_deref().unwrap_or(&auth_dir.join("config.json")), &lan_ips)?;
    }

    let web_dist = web_dist_override
        .or_else(|| cfg.web_dist.clone())
        .map(Ok).unwrap_or_else(harness_cli::web_assets::resolve_default_dist)?;
    let web_dist=std::fs::canonicalize(&web_dist).unwrap_or(web_dist);
    eprintln!("Web dist: {}",web_dist.display());
    if !web_dist.join("index.html").is_file() {
        eprintln!(
            "Warning: web/dist not found at {}; serving built-in fallback page (build web/ to enable UI).",
            web_dist.display()
        );
    }

    let store = Store::open(StoreConfig::new(&data))?;
    let mut server = Server::new(store.clone(), Allowlist::new(hosts, origins)?)?;
    let registry = cfg.build_registry_for_data(server.dispatcher.clone(), Some(data));
    if let Some(endpoint) = keeper_ipc {
        registry.set_keeper_processes(Arc::new(hot_process::ProcessClient(endpoint.clone())))?;
        registry.set_claude_bridge(Arc::new(harness_providers::ClaudeBridge::with_runner(
            Default::default(), Arc::new(hot::KeeperClaudeRunner::new(endpoint)),
        )));
    }
    registry.set_store(store.clone());
    registry.configure_catalog(effective_config,cfg.providers.clone());
    registry.check_all().await;
    if let Some(agy) = registry.agy_bridge() {
        let sessions = store.read_with(|c| {
            let mut query=c.prepare("SELECT id FROM session")?;
            let sessions=query.query_map([], |r|r.get::<_,String>(0))?.collect::<std::result::Result<std::collections::BTreeSet<_>,_>>()?;
            Ok(sessions)
        })?;
        if let Err(err)=agy.cleanup_stale_agents_for_sessions(&sessions) {
            eprintln!("Warning: AGY owned-agent cleanup skipped: {err}");
        }
    }
    if let Some(claude) = registry.claude_bridge() {
        let report = claude.startup_self_check().await;
        if !report.available {
            eprintln!(
                "Warning: claude-bridge unavailable/degraded: {}",
                report.error.as_deref().unwrap_or("unknown error")
            );
        } else if !report.rewind_available {
            eprintln!(
                "Warning: claude-bridge rewind_available=false (degraded to window-handoff only): {}",
                report.error.as_deref().unwrap_or("self-check failed")
            );
        }
        for w in &report.warnings {
            eprintln!("Warning: claude-bridge [{}]: {}", w.code, w.message);
        }
    }
    let runtime = Arc::new(RuntimeService::new(
        store,
        server.dispatcher.clone(),
        registry,
        cfg.to_tier_bindings(),
    )?);
    // config.json 改过的档位覆盖 DB 缓存 / Apply tier edits made in config.json over the DB cache.
    let synced = runtime.sync_config_tiers(&AppConfig::builtin_tier_bindings())?;
    if !synced.is_empty() {
        eprintln!("config.json tier bindings applied: {synced:?}");
    }
    let runtime_for_shutdown = Arc::clone(&runtime);
    server = server
        .with_runtime(runtime)
        .with_web_dist(web_dist);
    server
        .auth
        .bootstrap(&load_or_create_key(&auth_dir)?, now_ms())?;
    let auth = server.auth.clone();
    let ready = move || {
        eprintln!("Harness listening on 127.0.0.1:{port}");
        if !no_open {
            let opened = auth.issue_local_login(now_ms()).and_then(|token| {
                harness_cli::browser::open_local(port, &token).map_err(|_| harness_server::Error::internal())
            });
            // 不打印 URL、令牌或底层错误 / Never print the URL, token or underlying errors.
            eprintln!("{}", if opened.is_ok() { "Default browser launch command executed / 已执行默认浏览器打开命令" } else { "Browser launch failed; use local master-key login / 浏览器打开失败，请在电脑使用主密钥登录" });
        }
    };
    let sockets: Vec<SocketAddr> = lan_ips.iter().map(|ip| lan::socket_for(*ip, port)).collect();
    let serve_result = server
        .serve_lan_ready(
            port,
            sockets,
            ready,
            async {
                let _ = tokio::signal::ctrl_c().await;
            },
        )
        .await;
    // 服务退出（Ctrl+C 或监听失败）：关闭 agy / claude 桥接的全部会话与子进程并等待清理完成。
    // Service exit (Ctrl+C or listener failure): close both bridges' sessions and child processes.
    let (agy_sessions, claude_sessions) = runtime_for_shutdown
        .shutdown_backends(std::time::Duration::from_secs(5))
        .await;
    if agy_sessions > 0 || claude_sessions > 0 {
        eprintln!(
            "Harness shutdown: closed {agy_sessions} agy and {claude_sessions} claude bridge session(s)"
        );
    }
    serve_result?;
    Ok(())
}
