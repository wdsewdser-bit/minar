//! The gateways that the keeper owns: one per release, so a hot deploy does not cut running streams.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_types::ProviderError;
use tokio::time::{sleep, Instant};

use super::process::{check_port, gateway_error, launch, wait_ready, Health, ManagedChild};
use super::STARTUP_TIMEOUT;
use crate::keeper_http::{GenRefHooks, KeeperAgyGatewayInfo};

const HEALTH_CACHE_TTL: Duration = Duration::from_secs(5);
const STOP_GRACE: Duration = Duration::from_secs(2);
const DEFAULT_PORT: u16 = 8790;
const DEFAULT_PROXY_PORT: u16 = 18877;
const DEFAULT_UPSTREAM_PORT: u16 = 18878;
/// Launches of one gateway generation before a port conflict is reported to the caller.
const PORT_ATTEMPTS: usize = 3;

/// Gateway folder, service port, MITM proxy port, Go forwarder port.
type Launcher = dyn Fn(&Path, u16, u16, u16) -> Result<ManagedChild, String> + Send + Sync;
type Generations = HashMap<String, Generation>;

struct Generation {
    gen_id: String,
    gateway_dir: PathBuf,
    port: u16,
    proxy_port: u16,
    upstream_port: u16,
    child: ManagedChild,
    draining: bool,
    last_healthy_at: Instant,
}

impl Generation {
    fn info(&self) -> KeeperAgyGatewayInfo {
        gateway_info(self.port, self.gen_id.clone())
    }

    fn recently_healthy(&self) -> bool {
        self.last_healthy_at.elapsed() < HEALTH_CACHE_TTL
    }
}

fn gateway_info(port: u16, gen_id: String) -> KeeperAgyGatewayInfo {
    KeeperAgyGatewayInfo { url: format!("http://127.0.0.1:{port}"), port, gen_id }
}

/// The generation that new requests to this release use.
fn current<'a>(gens: &'a Generations, gateway_dir: &Path) -> Option<&'a Generation> {
    gens.values().find(|g| !g.draining && g.gateway_dir == gateway_dir)
}

/// Whether a gateway that exited early blamed a taken (or, on Windows, reserved) port.
fn is_port_conflict(error: &str) -> bool {
    ["already in use", "listen EACCES", "bind:"].iter().any(|needle| error.contains(needle))
}

/// Free ports for the service, the MITM proxy and the Go forwarder, if possible the `preferred` ones. The gateway binds
/// them itself, so someone can still take one before it does.
fn pick_ports(preferred: [u16; 3], used: &HashSet<u16>) -> Result<[u16; 3], ProviderError> {
    let bind = |port| TcpListener::bind((Ipv4Addr::LOCALHOST, port));
    let mut ports = [0; 3];
    let mut held = Vec::new(); // so that no port is picked twice
    for (preferred, port) in preferred.into_iter().zip(&mut ports) {
        let candidates = std::iter::once(preferred).filter(|port| !used.contains(port)).chain([0; 8]);
        for listener in candidates.filter_map(|port| bind(port).ok()) {
            let picked =
                listener.local_addr().map_err(|e| gateway_error(format!("reading a loopback port: {e}")))?.port();
            held.push(listener);
            if !used.contains(&picked) && check_port(picked).is_ok() {
                *port = picked;
                break;
            }
        }
        if *port == 0 {
            return Err(gateway_error("no free loopback port".to_owned()));
        }
    }
    Ok(ports)
}

/// Keeper-owned generational AGY gateway pool (Option C).
///
/// Survives brain restarts across hot-deploys so in-flight HTTP SSE streams through the local
/// AGY gateway never drop. When a new release ships an updated `sidecars/agy-gateway`, the old
/// generation stays alive while `active_streams > 0` and auto-reaps as soon as its last stream
/// finishes, while new requests immediately start on a new generation bound to a free loopback port.
pub struct KeeperAgyGatewayPool {
    health: Health,
    generations: tokio::sync::Mutex<Generations>,
    refcounts: Arc<Mutex<HashMap<String, usize>>>,
    draining_gens: Arc<Mutex<HashSet<String>>>,
    seq: AtomicU64,
    startup_timeout: Duration,
    launcher: Box<Launcher>,
    /// Preferred MITM proxy and Go forwarder ports; a busy one is replaced by a free port.
    internal_ports: (u16, u16),
}

impl Default for KeeperAgyGatewayPool {
    fn default() -> Self {
        Self::new()
    }
}

impl KeeperAgyGatewayPool {
    pub fn new() -> Self {
        let env_port = |names: &[&str], default: u16| {
            names.iter().find_map(|name| std::env::var(name).ok()?.parse::<u16>().ok()).unwrap_or(default)
        };
        Self {
            health: Health::new(),
            generations: Default::default(),
            refcounts: Default::default(),
            draining_gens: Default::default(),
            seq: AtomicU64::new(1),
            startup_timeout: STARTUP_TIMEOUT,
            launcher: Box::new(|dir, port, proxy, upstream| launch(dir, port, Some((proxy, upstream)))),
            internal_ports: (
                env_port(&["AGY_GW_PROXY_PORT"], DEFAULT_PROXY_PORT),
                env_port(&["AGY_GW_FORWARD_PORT", "AGY_GW_UPSTREAM_PORT"], DEFAULT_UPSTREAM_PORT),
            ),
        }
    }

    pub fn gen_ref_hooks(self: &Arc<Self>) -> GenRefHooks {
        let acquire_pool = Arc::clone(self);
        let release_pool = Arc::clone(self);
        GenRefHooks {
            on_acquire: Arc::new(move |gen_id: &str| {
                acquire_pool.acquire_gen(gen_id);
            }),
            on_release: Arc::new(move |gen_id: &str| {
                release_pool.release_gen(gen_id);
            }),
        }
    }

    pub fn acquire_gen(&self, gen_id: &str) {
        if gen_id.is_empty() {
            return;
        }
        let mut counts = self.refcounts.lock().unwrap();
        *counts.entry(gen_id.to_owned()).or_insert(0) += 1;
    }

    pub fn release_gen(self: &Arc<Self>, gen_id: &str) {
        if gen_id.is_empty() {
            return;
        }
        let should_reap = {
            let mut counts = self.refcounts.lock().unwrap();
            let remaining = match counts.get_mut(gen_id) {
                Some(c) if *c > 1 => {
                    *c -= 1;
                    *c
                }
                _ => {
                    counts.remove(gen_id);
                    0
                }
            };
            remaining == 0 && self.draining_gens.lock().unwrap().contains(gen_id)
        };
        if should_reap {
            let pool = Arc::clone(self);
            let gid = gen_id.to_owned();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    pool.reap_draining_gen(&gid).await;
                });
            }
        }
    }

    /// Marks a generation for `release_gen` to reap with its last stream; false if it has none.
    /// Both sides decide under the refcount lock: a last stream ending right here is either
    /// already gone or finds the mark, so no generation is left behind.
    fn mark_draining_if_active(&self, gen_id: &str) -> bool {
        let counts = self.refcounts.lock().unwrap();
        let active = counts.get(gen_id).copied().unwrap_or(0) > 0;
        if active {
            self.draining_gens.lock().unwrap().insert(gen_id.to_owned());
        }
        active
    }

    async fn reap_draining_gen(&self, gen_id: &str) {
        let removed = {
            let still_zero = self.refcounts.lock().unwrap().get(gen_id).copied().unwrap_or(0) == 0;
            if !still_zero {
                return;
            }
            let mut gens = self.generations.lock().await;
            if gens.get(gen_id).is_some_and(|g| g.draining) {
                self.draining_gens.lock().unwrap().remove(gen_id);
                gens.remove(gen_id)
            } else {
                None
            }
        };
        if let Some(mut gen) = removed {
            gen.child.stop(STOP_GRACE).await;
        }
    }

    pub async fn ensure_gateway(
        &self,
        gateway_dir: PathBuf,
        preferred_port: Option<u16>,
    ) -> Result<KeeperAgyGatewayInfo, ProviderError> {
        let gateway_dir = std::fs::canonicalize(&gateway_dir).unwrap_or(gateway_dir);
        let preferred = preferred_port.unwrap_or(DEFAULT_PORT);
        check_port(preferred)?;

        // Probe an older generation without holding the lock across HTTP I/O.
        let candidate = {
            let mut gens = self.generations.lock().await;
            self.forget_dead(&mut gens);
            match current(&gens, &gateway_dir) {
                Some(g) if g.recently_healthy() => return Ok(g.info()),
                Some(g) => Some((g.info(), g.child.id())),
                None => None,
            }
        };
        if let Some((info, pid)) = candidate {
            if self.still_healthy(&info, pid).await {
                return Ok(info);
            }
        }

        let mut gens = self.generations.lock().await;
        self.forget_dead(&mut gens);
        // Another caller may have started one while this one waited.
        if let Some(g) = current(&gens, &gateway_dir).filter(|g| g.recently_healthy()) {
            return Ok(g.info());
        }
        // A gateway that someone else runs on the preferred port is used as it is.
        if !gens.values().any(|g| g.port == preferred) && self.health.ready(preferred, None).await {
            return Ok(gateway_info(preferred, String::new()));
        }
        self.retire_other_releases(&mut gens, &gateway_dir).await;
        let generation = self.start(&gens, gateway_dir, preferred).await?;
        let info = generation.info();
        gens.insert(info.gen_id.clone(), generation);
        Ok(info)
    }

    fn forget_dead(&self, gens: &mut Generations) {
        gens.retain(|id, g| {
            let alive = !matches!(g.child.status(), Ok(Some(_)));
            if !alive {
                self.draining_gens.lock().unwrap().remove(id);
            }
            alive
        });
    }

    /// A generation that fails two probes gets no new requests: it is stopped, or drained while streams run on it.
    async fn still_healthy(&self, info: &KeeperAgyGatewayInfo, pid: u32) -> bool {
        let mut ok = self.health.ready(info.port, Some(pid)).await;
        if !ok {
            // Absorb a brief garbage collection pause.
            sleep(Duration::from_millis(150)).await;
            ok = self.health.ready(info.port, Some(pid)).await;
        }
        let mut gens = self.generations.lock().await;
        let Some(g) = gens.get_mut(&info.gen_id) else { return false };
        if ok {
            if !g.draining {
                g.last_healthy_at = Instant::now();
            }
            return !g.draining;
        }
        self.retire(&mut gens, &info.gen_id).await;
        false
    }

    async fn retire_other_releases(&self, gens: &mut Generations, gateway_dir: &Path) {
        let others: Vec<_> = gens
            .iter()
            .filter(|(_, g)| !g.draining && g.gateway_dir != gateway_dir)
            .map(|(id, _)| id.clone())
            .collect();
        for id in others {
            self.retire(gens, &id).await;
        }
    }

    /// Stops a generation now if it is idle, else with its last stream.
    async fn retire(&self, gens: &mut Generations, gen_id: &str) {
        if self.mark_draining_if_active(gen_id) {
            if let Some(g) = gens.get_mut(gen_id) {
                g.draining = true;
            }
        } else if let Some(mut g) = gens.remove(gen_id) {
            self.draining_gens.lock().unwrap().remove(gen_id);
            g.child.stop(STOP_GRACE).await;
        }
    }

    /// Starts a generation next to those in `gens`, which keep their ports.
    async fn start(
        &self,
        gens: &Generations,
        gateway_dir: PathBuf,
        preferred: u16,
    ) -> Result<Generation, ProviderError> {
        // Ports of our own live generations, plus those a failed attempt found taken.
        let mut used: HashSet<u16> = gens.values().flat_map(|g| [g.port, g.proxy_port, g.upstream_port]).collect();
        let mut attempt = 1;
        loop {
            let (proxy, upstream) = self.internal_ports;
            let ports = pick_ports([preferred, proxy, upstream], &used)?;
            let [port, proxy_port, upstream_port] = ports;
            let child = (self.launcher)(&gateway_dir, port, proxy_port, upstream_port).map_err(gateway_error)?;
            match wait_ready(child, &self.health, port, self.startup_timeout).await {
                Ok(child) => {
                    return Ok(Generation {
                        gen_id: format!("agygw-{}", self.seq.fetch_add(1, Ordering::Relaxed)),
                        gateway_dir,
                        port,
                        proxy_port,
                        upstream_port,
                        child,
                        draining: false,
                        last_healthy_at: Instant::now(),
                    })
                }
                // Someone took a port between the check above and the bind: move to fresh ports instead
                // of failing the turn that is waiting for this gateway.
                Err(error) if attempt < PORT_ATTEMPTS && is_port_conflict(&error) => {
                    attempt += 1;
                    used.extend(ports);
                }
                Err(error) => return Err(gateway_error(error)),
            }
        }
    }

    pub async fn shutdown(&self, grace: Duration) {
        let mut gens = self.generations.lock().await;
        let all: Vec<_> = gens.drain().collect();
        drop(gens);
        self.draining_gens.lock().unwrap().clear();
        for (_, mut gen) in all {
            gen.child.stop(grace).await;
        }
    }
}

#[cfg(test)]
#[path = "pool_tests.rs"]
mod tests;
