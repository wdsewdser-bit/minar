//! Harness CLI 入口（W11 装配 + W16a 局域网入口）/ Harness CLI entrypoint (W11 wiring + W16a LAN ingress).

mod backup_verify;
mod build_identity;
mod hot;
mod hot_bridge;
mod hot_http;
mod hot_ipc;
mod hot_managed;
mod hot_process;
mod hot_switch;
mod ops;

use std::{error::Error, future::Future, net::SocketAddr, path::PathBuf, pin::Pin, sync::Arc};

use harness_cli::config::{resolve_lan_addresses, AppConfig};
use harness_server::{
    auth::{load_or_create_key, now_ms, Allowlist},
    lan,
    runtime_bridge::RuntimeService,
    Server,
};
use harness_store::{Store, StoreConfig};

type CliResult = Result<(), Box<dyn Error>>;
type BrainStart = (String, String, PathBuf, hot_managed::Commands);

#[tokio::main]
async fn main() -> CliResult {
    harness_server::set_backend_build_commit(build_identity::compiled_commit());
    let mut args = std::env::args().skip(1);
    let command = args.next();
    match command.as_deref() {
        Some("backup") => std::process::exit(backup_verify::entry(&args.collect::<Vec<_>>())),
        Some("vacuum") => {
            let args: Vec<_> = args.collect();
            match args.as_slice() {
                [flag, dir] if flag == "--data-dir" && !dir.is_empty() => {
                    Store::vacuum_database(std::path::Path::new(dir))?;
                    Ok(())
                }
                _ => Err("Usage: harness vacuum --data-dir DIR (run while idle; allow 2x database size in free space)"
                    .into()),
            }
        }
        Some("build-commit") => build_identity::report(args.next()),
        Some("ops") => ops::entry(args.collect()),
        Some("keeper") => keeper_entry(args.collect()).await,
        Some("deploy") => {
            let args: Vec<_> = args.collect();
            match args.as_slice() {
                [hot, release, flag, endpoint] if hot == "--hot" && flag == "--keeper-ipc" => {
                    println!("{}", hot::queue_deploy(endpoint, std::path::Path::new(release), None).await?);
                    Ok(())
                }
                _ => Err("Usage: harness deploy --hot <staged-release> --keeper-ipc <local-endpoint>".into()),
            }
        }
        Some("serve") => server_entry(args, None).await,
        Some("__keeper_brain") => {
            let mode = args.next().ok_or("missing brain mode")?;
            let endpoint = args.next().ok_or("missing keeper endpoint")?;
            let release = PathBuf::from(args.next().ok_or("missing staged release")?);
            let mut commands = hot_managed::read_commands();
            if commands.recv().await.as_ref().and_then(|x| x["op"].as_str()) != Some("start") {
                return Err("managed brain not started by supervisor".into());
            }
            server_entry(args, Some((mode, endpoint, release, commands))).await
        }
        _ => {
            let code = harness_cli::client::entry(command, args.collect()).await;
            std::process::exit(code);
        }
    }
}

// Construct and box host futures outside the dispatcher's stack frame. In a debug build
// that frame is already active when the CLI client's reconnect path needs the Windows stack.
#[inline(never)]
fn keeper_entry(args: Vec<String>) -> Pin<Box<impl Future<Output = CliResult>>> {
    Box::pin(hot::entry(args))
}

#[inline(never)]
fn server_entry(
    args: std::iter::Skip<std::env::Args>,
    managed: Option<BrainStart>,
) -> Pin<Box<impl Future<Output = CliResult>>> {
    Box::pin(serve(args, managed))
}

async fn serve(mut args: std::iter::Skip<std::env::Args>, mut managed: Option<BrainStart>) -> CliResult {
    let home = harness_cli::paths::harness_home()?;
    let mut port = harness_cli::paths::default_port()?;
    let mut data = home.join("data");
    let mut auth_dir = home;
    let mut config_path: Option<PathBuf> = None;
    let mut keeper_ipc = None;
    let mut web_dist_override: Option<PathBuf> = managed.as_ref().map(|m| m.2.join("web/dist"));
    let mut hosts = Vec::new();
    let mut origins = Vec::new();
    let mut lan_enabled = false;
    let mut no_open = managed.is_some();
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
        if arg == "--no-open" {
            no_open = true;
            continue;
        }
        if arg == "--save-lan" {
            save_lan = true;
            continue;
        }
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
    harness_providers::capabilities::set_model_data_dir(&data);
    let _keeper_owner = match keeper_ipc.as_deref() {
        Some(endpoint) if managed.is_none() => Some(hot::register_cold_brain(endpoint).await?),
        _ => None,
    };
    if let Some((_, endpoint, _, _)) = &managed {
        keeper_ipc = Some(endpoint.clone());
    }
    Allowlist::add_loopback(port, &mut hosts, &mut origins);

    let effective_config = config_path.clone().unwrap_or_else(|| auth_dir.join("config.json"));
    let mut hot_manifest = None;
    if let Some((mode, _, release, commands)) = &mut managed {
        match mode.as_str() {
            "initial" => {}
            "standby" => {
                hot::preflight(release, &data, &effective_config)?;
                hot_managed::frame(serde_json::json!({"ok":true,"phase":"prepared"}))?;
                while let Some(cmd) = commands.recv().await {
                    let m = cmd["manifest"].as_str().ok_or("missing handoff manifest")?;
                    match cmd["op"].as_str() {
                        Some("validate") => {
                            let result = RuntimeService::hot_validate_manifest(m.as_bytes());
                            hot_managed::frame(hot_managed::reply(result))?;
                        }
                        Some("attach") => {
                            RuntimeService::hot_validate_manifest(m.as_bytes())?;
                            hot_manifest = Some(m.as_bytes().to_vec());
                            break;
                        }
                        _ => return Err("expected validate/attach before GO".into()),
                    }
                }
                if hot_manifest.is_none() {
                    return Err("standby cancelled before attach".into());
                }
            }
            _ => return Err("unknown brain mode".into()),
        }
    }
    let cfg = if hot_manifest.is_some() {
        let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(&effective_config)?)?;
        AppConfig::parse_current_config(raw)?
    } else {
        AppConfig::load(config_path.as_deref(), &auth_dir)?
    };
    if !effective_config.is_file() {
        std::fs::create_dir_all(&auth_dir)?;
        let mut value = serde_json::to_value(&cfg)?;
        value["schema_version"] = serde_json::json!(AppConfig::CURRENT_SCHEMA_VERSION);
        std::fs::write(&effective_config, serde_json::to_string_pretty(&value)?)?;
    }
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
        .map(Ok)
        .unwrap_or_else(harness_cli::web_assets::resolve_default_dist)?;
    let web_dist = std::fs::canonicalize(&web_dist).unwrap_or(web_dist);
    eprintln!("Web dist: {}", web_dist.display());
    if !web_dist.join("index.html").is_file() {
        eprintln!(
            "Warning: web/dist not found at {}; serving built-in fallback page (build web/ to enable UI).",
            web_dist.display()
        );
    }

    let store = if hot_manifest.is_some() {
        Store::open_hot(StoreConfig::new(&data))?
    } else {
        Store::open(StoreConfig::new(&data))?
    };
    let allowlist = Allowlist::new(hosts, origins)?;
    let mut server = if hot_manifest.is_some() {
        Server::new_hot(store.clone(), allowlist)?
    } else {
        Server::new(store.clone(), allowlist)?
    };
    let registry = cfg.build_registry_for_data(server.dispatcher.clone(), Some(data));
    if let Some(endpoint) = keeper_ipc {
        registry.set_keeper_processes(Arc::new(hot_process::ProcessClient(endpoint.clone())))?;
        registry.set_keeper_http(Arc::new(hot_http::HttpClient(endpoint.clone())));
        registry.set_keeper_agy_gateway(Arc::new(hot_http::AgyGatewayClient(endpoint.clone())));
        if managed.is_some() {
            registry.allow_background_breakaway();
            let address = endpoint.clone();
            registry.agy_mcp().set_hot_keeper_endpoint(endpoint.clone());
            registry.agy_mcp().set_hot_deployer(move |sid, release| {
                let address = address.clone();
                Box::pin(
                    async move { hot::queue_deploy(&address, &release, Some(&sid)).await.map_err(|e| e.to_string()) },
                )
            });
        }
        registry.set_claude_bridge(Arc::new(harness_providers::ClaudeBridge::with_runner(
            Default::default(),
            Arc::new(hot::KeeperClaudeRunner::new(endpoint)),
        )));
    }
    registry.set_store(store.clone());
    registry.configure_catalog(effective_config, cfg.providers.clone());
    if hot_manifest.is_none() {
        if let Some(agy) = registry.agy_bridge() {
            let sessions = store.read_with(|c| {
                let mut query = c.prepare("SELECT id FROM session")?;
                let sessions = query
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
                Ok(sessions)
            })?;
            if let Err(err) = agy.cleanup_stale_agents_for_sessions(&sessions) {
                eprintln!("Warning: AGY owned-agent cleanup skipped: {err}");
            }
        }
        // Set up the selected-provider completion handles before interrupted
        // inputs are resumed; the listener still waits for recovery and auth.
        registry.start_initial_provider_checks();
    }
    let runtime = if let Some(bytes) = hot_manifest.as_deref() {
        let r = Arc::new(RuntimeService::assemble_pre_resume(
            store.clone(),
            server.dispatcher.clone(),
            registry,
            cfg.to_tier_bindings(),
        ));
        r.hot_bind_manifest(bytes).await?;
        r
    } else {
        let r =
            Arc::new(RuntimeService::new(store.clone(), server.dispatcher.clone(), registry, cfg.to_tier_bindings())?);
        let synced = r.sync_config_tiers(&AppConfig::builtin_tier_bindings())?;
        if !synced.is_empty() {
            eprintln!("config.json tier bindings applied: {synced:?}");
        }
        for (tier, provider) in r.tiers_without_provider().unwrap_or_default() {
            eprintln!("Warning: tier {tier:?} uses provider {provider}, which is not configured; choose another one in Settings / 档位 {tier:?} 指向没有配置的供应商 {provider}，请在设置里重新选择");
        }
        r
    };
    let runtime_for_shutdown = Arc::clone(&runtime);
    server = server.with_runtime(runtime).with_web_dist(web_dist);
    if let Some(script) = codex_companion_script() {
        server = server.with_codex_companion(&auth_dir, script);
    }
    if managed.is_some() {
        server = server.with_web_overlay(&auth_dir, port)?;
    }
    let master_key = load_or_create_key(&auth_dir)?;
    // Hot switches skip bootstrap but must derive the same CSRF seed, or open pages get 403 on stop/upload.
    harness_server::auth::init_csrf_seed(&master_key);
    if hot_manifest.is_none() {
        server.auth.bootstrap(&master_key, now_ms())?;
    }
    let auth = server.auth.clone();
    let ready = move || {
        eprintln!("Harness listening on 127.0.0.1:{port}");
        if !no_open {
            let opened = auth.issue_local_login(now_ms()).and_then(|token| {
                harness_cli::browser::open_local(port, &token).map_err(|_| harness_server::Error::internal())
            });
            // 不打印 URL、令牌或底层错误 / Never print the URL, token or underlying errors.
            eprintln!(
                "{}",
                if opened.is_ok() {
                    "Default browser launch command executed / 已执行默认浏览器打开命令"
                } else {
                    "Browser launch failed; use local master-key login / 浏览器打开失败，请在电脑使用主密钥登录"
                }
            );
        }
    };
    let sockets: Vec<SocketAddr> = lan_ips.iter().map(|ip| lan::socket_for(*ip, port)).collect();
    if let Some((_, _, _, commands)) = managed {
        return Box::pin(hot_managed::serve_brain(
            server,
            runtime_for_shutdown,
            store,
            port,
            sockets,
            hot_manifest,
            commands,
        ))
        .await;
    }
    let serve_result = server
        .serve_lan_ready(port, sockets, ready, async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await;
    // 服务退出（Ctrl+C 或监听失败）：关闭 agy / claude 桥接的全部会话与子进程并等待清理完成。
    // Service exit (Ctrl+C or listener failure): close both bridges' sessions and child processes.
    let (agy_sessions, claude_sessions) =
        runtime_for_shutdown.shutdown_backends(std::time::Duration::from_secs(5)).await;
    if agy_sessions > 0 || claude_sessions > 0 {
        eprintln!("Harness shutdown: closed {agy_sessions} agy and {claude_sessions} claude bridge session(s)");
    }
    serve_result?;
    Ok(())
}

fn codex_companion_script() -> Option<PathBuf> {
    // A staged or installed release must run its own adjacent script, never
    // a stale source path captured by the compiler or a mutable web overlay.
    let adjacent = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("scripts/codex-persistent.mjs")))
        .filter(|script| script.is_file());
    if adjacent.is_some() {
        return adjacent;
    }
    #[cfg(debug_assertions)]
    {
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/codex-persistent.mjs");
        script.is_file().then_some(script)
    }
    #[cfg(not(debug_assertions))]
    None
}
