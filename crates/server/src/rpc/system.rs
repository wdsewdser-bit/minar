//! Host system health telemetry RPC (`system.health`).

use harness_types::DeviceScope::Read;

use super::registry::ExtRoute;
use crate::system_health::{
    collect_system_health, read_frontend_commit_sync, RuntimeHealthSnapshot,
};

pub(super) const EXT_ROUTES: &[ExtRoute] = &[ExtRoute::always(
    "system.health",
    Read,
    handler!(|server, _, _, _| {
        let runtime = match &server.runtime {
            Some(rt) => rt.hot_deploy_health(),
            None => RuntimeHealthSnapshot {
                hot_deploy_ready: true,
                ..Default::default()
            },
        };
        let frontend_commit = server
            .web_overlay
            .as_ref()
            .and_then(|o| {
                let pointer = std::fs::read_to_string(o.root.join("current")).ok()?;
                let commit = pointer.trim();
                if commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()) {
                    let dist = o.root.join("builds").join(commit);
                    if dist.join("index.html").is_file() {
                        return read_frontend_commit_sync(&dist);
                    }
                }
                None
            })
            .or_else(|| {
                server
                    .web_dist
                    .as_deref()
                    .and_then(read_frontend_commit_sync)
            });
        collect_system_health(
            &server.store,
            &server.rpc.instance_id,
            server.rpc_read_slots().available_permits(),
            frontend_commit,
            runtime,
        )
    }),
)];

#[cfg(test)]
mod tests {
    #[test]
    fn system_health_is_advertised_with_and_without_runtime() {
        assert!(crate::rpc::registry::advertised_methods(true).contains(&"system.health"));
        assert!(crate::rpc::registry::advertised_methods(false).contains(&"system.health"));
    }
}

