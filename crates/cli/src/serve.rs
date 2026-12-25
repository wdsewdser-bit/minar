//! `harness serve`: what was asked for, how the server is put together, and its end.

use crate::{
    browser,
    config::{resolve_lan_addresses, AppConfig},
    hot, hot_brain, hot_http, hot_process, CliResult, Usage,
};
use harness_server::{
    auth::{load_or_create_key, now_ms, Allowlist, Auth},
    lan,
    runtime_bridge::{ProviderRegistry, RuntimeService},
    Server,
};
use harness_store::{Store, StoreConfig};
use serde_json::{json, Value};
use std::{
    error::Error,
    io::IsTerminal,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

type Fallible<T> = Result<T, Box<dyn Error>>;

const USAGE: &str = "Usage: harness serve [--port PORT] [--data-dir DIR] [--auth-dir DIR] [--config FILE] [--keeper-ipc LOCAL-ENDPOINT] [--web-dist DIR] [--host HOST] [--origin ORIGIN] [--lan] [--lan-address IP] [--save-lan] [--no-open]";

/// What the keeper hands to a server that it started and can replace while it runs.
pub(crate) struct Brain {
    pub(crate) mode: String,
    pub(crate) endpoint: String,
    pub(crate) release: PathBuf,
    pub(crate) commands: hot_brain::Commands,
}

impl Brain {
    /// A server that takes over waits here until the old one has handed over its work.
    /// The first server of a keeper has nothing to wait for.
    async fn handoff(&mut self, data: &Path, config: &Path) -> Fallible<Option<Vec<u8>>> {
        match self.mode.as_str() {
            "initial" => return Ok(None),
            "standby" => {}
            _ => return Err("unknown brain mode".into()),
        }
        hot::preflight(&self.release, data, config)?;
        hot_brain::frame(json!({"ok":true,"phase":"prepared"}))?;
        while let Some(command) = self.commands.recv().await {
            let manifest = command["manifest"].as_str().ok_or("missing handoff manifest")?.as_bytes();
            match command["op"].as_str() {
                Some("validate") => {
                    hot_brain::frame(hot_brain::reply(RuntimeService::hot_validate_manifest(manifest)))?;
                }
                Some("attach") => {
                    RuntimeService::hot_validate_manifest(manifest)?;
                    return Ok(Some(manifest.to_vec()));
                }
                _ => return Err("expected validate/attach before GO".into()),
            }
        }
        Err("standby cancelled before attach".into())
    }
}

#[derive(Debug, Default)]
struct ServeOptions {
    port: u16,
    data: PathBuf,
    auth_dir: PathBuf,
    config: Option<PathBuf>,
    keeper_ipc: Option<String>,
    web_dist: Option<PathBuf>,
    hosts: Vec<String>,
    origins: Vec<String>,
    lan: bool,
    lan_addresses: Vec<String>,
    save_lan: bool,
    no_open: bool,
}

impl ServeOptions {
    /// Nothing when only the usage text was asked for.
    fn parse(args: Vec<String>) -> Fallible<Option<Self>> {
        let mut options = Self::default();
        let (mut port, mut data, mut auth_dir) = (None, None, None);
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--help" | "-h" => return Ok(None),
                "--lan" => options.lan = true,
                "--no-open" => options.no_open = true,
                "--save-lan" => options.save_lan = true,
                "--port" | "--data-dir" | "--auth-dir" | "--config" | "--web-dist" | "--keeper-ipc" | "--host"
                | "--origin" | "--lan-address" => {
                    let value = args
                        .next()
                        .filter(|value| !value.is_empty() && !value.starts_with("--"))
                        .ok_or_else(|| Usage(format!("{arg} needs a value")))?;
                    match arg.as_str() {
                        "--port" => port = Some(port_number(&value)?),
                        "--data-dir" => data = Some(PathBuf::from(value)),
                        "--auth-dir" => auth_dir = Some(PathBuf::from(value)),
                        "--config" => options.config = Some(PathBuf::from(value)),
                        "--web-dist" => options.web_dist = Some(PathBuf::from(value)),
                        "--keeper-ipc" => options.keeper_ipc = Some(value),
                        "--host" => options.hosts.push(value),
                        "--origin" => options.origins.push(value),
                        _ => options.lan_addresses.push(value),
                    }
                }
                _ => return Err(Usage(format!("unknown option {arg}; use harness serve --help")).into()),
            }
        }
        options.port = port.map_or_else(crate::paths::default_port, Ok).map_err(Usage)?;
        options.data = data.map_or_else(|| Ok(crate::paths::harness_home()?.join("data")), Fallible::Ok)?;
        options.auth_dir = auth_dir.map_or_else(crate::paths::harness_home, Ok)?;
        Ok(Some(options))
    }

    fn config_file(&self) -> PathBuf {
        self.config.clone().unwrap_or_else(|| self.auth_dir.join("config.json"))
    }

    fn web_dist(&self, config: &AppConfig, brain: Option<&Brain>) -> PathBuf {
        let web_dist = self
            .web_dist
            .clone()
            .or_else(|| brain.map(|brain| brain.release.join("web/dist")))
            .or_else(|| config.web_dist.clone())
            .or_else(|| harness_process::resource("web/dist"))
            .unwrap_or_else(|| PathBuf::from("web/dist"));
        let web_dist = std::fs::canonicalize(&web_dist).unwrap_or(web_dist);
        eprintln!("Web dist: {}", web_dist.display());
        if !web_dist.join("index.html").is_file() {
            eprintln!(
                "Warning: web/dist not found at {}; serving built-in fallback page (build web/ to enable UI).",
                web_dist.display()
            );
        }
        web_dist
    }
}

fn port_number(text: &str) -> Result<u16, Usage> {
    let port = text.parse().ok().filter(|port| *port != 0);
    port.ok_or_else(|| Usage(format!("--port {text}: use a number from 1 to 65535")))
}

pub(crate) async fn serve(args: Vec<String>, mut brain: Option<Brain>) -> CliResult {
    let Some(mut options) = ServeOptions::parse(args)? else {
        println!("{USAGE}");
        return Ok(());
    };
    let port = options.port;
    harness_providers::capabilities::set_model_data_dir(&options.data);
    let _keeper_owner = match (&options.keeper_ipc, &brain) {
        (Some(endpoint), None) => Some(hot::register_cold_brain(endpoint).await?),
        _ => None,
    };
    let keeper = brain.as_ref().map(|brain| brain.endpoint.clone()).or(options.keeper_ipc.take());
    Allowlist::add_loopback(port, &mut options.hosts, &mut options.origins);

    let config_file = options.config_file();
    let handoff = match &mut brain {
        Some(brain) => brain.handoff(&options.data, &config_file).await?,
        None => None,
    };
    let (config, lan_addresses) = configure(&mut options, &config_file, handoff.is_some())?;
    let web_dist = options.web_dist(&config, brain.as_ref());

    let allowlist_of = |options: &ServeOptions| Allowlist::new(options.hosts.clone(), options.origins.clone());
    let (store, mut server) = if handoff.is_some() {
        let store = Store::open_hot(StoreConfig::new(&options.data))?;
        let server = Server::new_hot(store.clone(), allowlist_of(&options)?)?;
        (store, server)
    } else {
        let store = Store::open(StoreConfig::new(&options.data))?;
        let server = Server::new(store.clone(), allowlist_of(&options)?)?;
        (store, server)
    };
    let registry = config.build_registry_for_data(server.dispatcher.clone(), Some(options.data.clone()));
    if let Some(endpoint) = keeper {
        work_through_keeper(&registry, endpoint, brain.is_some())?;
    }
    registry.set_store(store.clone());
    registry.configure_catalog(config_file, config.providers.clone());
    if handoff.is_none() {
        remove_stale_agents(&registry, &store)?;
        // Set up the selected-provider completion handles before interrupted
        // inputs are resumed; the listener still waits for recovery and auth.
        registry.start_initial_provider_checks();
    }
    let runtime = match handoff.as_deref() {
        Some(manifest) => {
            let tiers = config.to_tier_bindings();
            let runtime =
                RuntimeService::assemble_pre_resume(store.clone(), server.dispatcher.clone(), registry, tiers);
            let runtime = Arc::new(runtime);
            runtime.hot_bind_manifest(manifest).await?;
            runtime
        }
        None => start_runtime(&config, &store, &server, registry)?,
    };

    let runtime_for_shutdown = Arc::clone(&runtime);
    server = server.with_runtime(runtime).with_web_dist(web_dist);
    if let Some(script) = harness_process::resource("scripts/codex-persistent.mjs") {
        server = server.with_codex_companion(&options.auth_dir, script);
    }
    if brain.is_some() {
        server = server.with_web_overlay(&options.auth_dir, port)?;
    }
    let master_key = load_or_create_key(&options.auth_dir)?;
    // Hot switches skip bootstrap but must derive the same CSRF seed, or open pages get 403 on stop/upload.
    harness_server::auth::init_csrf_seed(&master_key);
    if handoff.is_none() {
        server.auth.bootstrap(&master_key, now_ms())?;
    }
    let sockets: Vec<SocketAddr> = lan_addresses.iter().map(|ip| lan::socket_for(*ip, port)).collect();
    if let Some(brain) = brain {
        let commands = brain.commands;
        return Box::pin(hot_brain::serve_brain(server, runtime_for_shutdown, store, port, sockets, handoff, commands))
            .await;
    }
    let (auth, no_open) = (server.auth.clone(), options.no_open);
    let ready = move || {
        eprintln!("Harness listening on 127.0.0.1:{port}");
        if !no_open {
            eprintln!("{}", open_page(&auth, port));
        }
    };
    let served = server
        .serve_lan_ready(port, sockets, ready, async {
            let _ = crate::shutdown::requested().await;
        })
        .await;
    // Ctrl+C or a failed listener: end the sessions of both bridges with their child processes.
    let (agy_sessions, claude_sessions) = runtime_for_shutdown.shutdown_backends(Duration::from_secs(5)).await;
    if agy_sessions > 0 || claude_sessions > 0 {
        eprintln!("Harness shutdown: closed {agy_sessions} agy and {claude_sessions} claude bridge session(s)");
    }
    let end_browser = || harness_tools::browser::BrowserService::shutdown_global(Duration::from_secs(5));
    let _ = tokio::task::spawn_blocking(end_browser).await;
    Ok(served?)
}

/// Reads the config file, or writes the first one, and adds the LAN addresses to the hosts
/// and origins that requests may name.
fn configure(options: &mut ServeOptions, config_file: &Path, takes_over: bool) -> Fallible<(AppConfig, Vec<Ipv4Addr>)> {
    let config = if takes_over {
        // The old server still runs: nothing on disk may change yet.
        let value: Value = serde_json::from_slice(&std::fs::read(config_file)?)?;
        AppConfig::parse_current_config(value)?
    } else {
        AppConfig::load(options.config.as_deref(), &options.auth_dir)?
    };
    if !config_file.is_file() {
        config.create(config_file)?;
    }
    let mut lan = config.lan.clone();
    if options.save_lan {
        // The saved addresses may be those of another network, so look for them again.
        lan.addresses.clear();
    }
    let addresses = resolve_lan_addresses(&lan, options.lan, &options.lan_addresses)?;
    for ip in &addresses {
        options.hosts.push(lan::host_for(*ip, options.port));
        options.origins.push(lan::origin_for(*ip, options.port));
    }
    if options.save_lan {
        AppConfig::save_lan(config_file, &addresses)?;
    }
    Ok((config, addresses))
}

/// Child processes and connections belong to the keeper, so that they outlive this server.
fn work_through_keeper(registry: &ProviderRegistry, endpoint: String, replaceable: bool) -> CliResult {
    registry.set_keeper_processes(Arc::new(hot_process::ProcessClient::new(endpoint.clone())))?;
    registry.set_keeper_http(Arc::new(hot_http::HttpClient(endpoint.clone())));
    registry.set_keeper_agy_gateway(Arc::new(hot_http::AgyGatewayClient(endpoint.clone())));
    if replaceable {
        registry.allow_background_breakaway();
        let address = endpoint.clone();
        registry.bridge_mcp().set_hot_keeper_endpoint(endpoint.clone());
        registry.bridge_mcp().set_hot_deployer(move |sid, release| {
            let address = address.clone();
            Box::pin(async move { hot::queue_deploy(&address, &release, Some(&sid)).await.map_err(|e| e.to_string()) })
        });
    }
    registry.set_claude_bridge(Arc::new(harness_providers::ClaudeBridge::with_runner(
        Default::default(),
        Arc::new(hot::KeeperClaudeRunner::new(endpoint)),
    )));
    Ok(())
}

/// AGY agents of sessions that no longer exist.
fn remove_stale_agents(registry: &ProviderRegistry, store: &Store) -> CliResult {
    let Some(agy) = registry.agy_bridge() else { return Ok(()) };
    let sessions = store.read_with(|c| {
        let mut query = c.prepare("SELECT id FROM session")?;
        let sessions =
            query.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<std::collections::BTreeSet<_>, _>>()?;
        Ok(sessions)
    })?;
    if let Err(err) = agy.cleanup_stale_agents_for_sessions(&sessions) {
        eprintln!("Warning: AGY owned-agent cleanup skipped: {err}");
    }
    Ok(())
}

fn start_runtime(
    config: &AppConfig,
    store: &Store,
    server: &Server,
    registry: Arc<ProviderRegistry>,
) -> Fallible<Arc<RuntimeService>> {
    let tiers = config.to_tier_bindings();
    let runtime = Arc::new(RuntimeService::new(store.clone(), server.dispatcher.clone(), registry, tiers)?);
    let synced = runtime.sync_config_tiers(&AppConfig::builtin_tier_bindings())?;
    if !synced.is_empty() {
        eprintln!("config.json tier bindings applied: {synced:?}");
    }
    for (tier, provider) in runtime.tiers_without_provider().unwrap_or_default() {
        eprintln!(
            "Warning: tier {tier:?} uses provider {provider}, which is not configured; choose another one in Settings"
        );
    }
    Ok(runtime)
}

/// Opens the page and says how it went. The address signs in whoever has it, so it is
/// shown on a terminal only, never in a log file.
fn open_page(auth: &Auth, port: u16) -> String {
    let address = auth.issue_local_login(now_ms()).ok().and_then(|token| browser::local_url(port, &token).ok());
    match address {
        Some(address) if browser::open(&address).is_ok() => "Opened Harness in the default browser".to_owned(),
        Some(address) if std::io::stderr().is_terminal() => {
            format!("No browser could be opened. Open this address on this computer within a minute: {address}")
        }
        _ => format!("No browser could be opened. Sign in with the master key at http://127.0.0.1:{port}/"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Fallible<Option<ServeOptions>> {
        ServeOptions::parse(args.iter().map(|arg| (*arg).to_owned()).collect())
    }

    #[test]
    fn a_wrong_serve_option_is_named_and_is_a_usage_error() {
        for (args, message) in [
            (vec!["--frob"], "unknown option --frob; use harness serve --help"),
            (vec!["--data-dir"], "--data-dir needs a value"),
            (vec!["--data-dir", "--lan"], "--data-dir needs a value"),
            (vec!["--port", "0"], "--port 0: use a number from 1 to 65535"),
            (vec!["--port", "http"], "--port http: use a number from 1 to 65535"),
        ] {
            let error = parse(&args).unwrap_err();
            assert_eq!(error.to_string(), message);
            assert!(error.is::<Usage>());
        }
        assert!(parse(&["--port", "9000", "-h"]).unwrap().is_none());
    }

    #[test]
    fn serve_options_reach_their_fields() {
        let options = parse(&[
            "--port",
            "9000",
            "--data-dir",
            "d",
            "--auth-dir",
            "a",
            "--host",
            "h1",
            "--host",
            "h2",
            "--origin",
            "o",
            "--lan",
            "--lan-address",
            "10.0.0.2",
            "--save-lan",
            "--no-open",
            "--web-dist",
            "w",
            "--keeper-ipc",
            "k",
        ])
        .unwrap()
        .unwrap();
        assert_eq!((options.port, &options.data, &options.auth_dir), (9000, &"d".into(), &"a".into()));
        assert_eq!((options.hosts.len(), options.origins.len()), (2, 1));
        assert_eq!(options.lan_addresses, ["10.0.0.2"]);
        assert!(options.lan && options.save_lan && options.no_open);
        assert_eq!((options.web_dist.clone(), options.keeper_ipc.as_deref()), (Some("w".into()), Some("k")));
        assert_eq!(options.config_file(), Path::new("a").join("config.json"));
        let given = parse(&["--auth-dir", "a", "--config", "c.json"]).unwrap().unwrap();
        assert_eq!(given.config_file(), Path::new("c.json"));
    }

    #[test]
    fn saving_the_lan_looks_for_its_addresses_again() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.json");
        let old = "10.255.255.254";
        let mut config = AppConfig::default();
        config.lan.enabled = true;
        config.lan.addresses = vec![old.to_owned()];
        config.create(&file).unwrap();
        let start = |args: &[&str]| {
            let mut options = parse(args).unwrap().unwrap();
            options.auth_dir = dir.path().to_owned();
            configure(&mut options, &file, false).map(|(_, addresses)| addresses)
        };
        let old: Ipv4Addr = old.parse().unwrap();
        assert_eq!(start(&["--lan"]).unwrap(), [old]);
        match start(&["--lan", "--save-lan"]) {
            Ok(found) => {
                assert!(!found.contains(&old), "{found:?}");
                assert_eq!(start(&["--lan"]).unwrap(), found);
            }
            Err(error) => assert!(error.to_string().contains("no private IPv4"), "{error}"),
        }
    }
}
