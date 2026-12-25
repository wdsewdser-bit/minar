//! The state of the server and of the machine it runs on.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;
use crate::system_health::{collect_system_health, RuntimeHealthSnapshot};

pub(super) const ROUTES: &[Route] = &[Route::core(
    SystemHealth,
    Read,
    handler!(|server, _, _, _| {
        let runtime = match &server.runtime {
            Some(rt) => rt.hot_deploy_health(),
            None => RuntimeHealthSnapshot { hot_deploy_ready: true, ..Default::default() },
        };
        collect_system_health(
            &server.store,
            &server.rpc.instance_id,
            server.rpc_read_slots().available_permits(),
            server.web_commit_now(),
            runtime,
        )
    }),
)
.parallel()];
