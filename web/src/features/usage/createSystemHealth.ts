import { createEffect, createSignal } from "solid-js";
import { createPoll } from "../../lib/poll.ts";
import type { Can } from "../../rpc/can.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import { normalizeSystemHealth, type SystemHealthInfo } from "./systemHealth.ts";

const POLL_MS = 20_000;

/** The disks, the database and the running work of the server, for as long as it offers them. */
export function createSystemHealth(deps: { client: HarnessRpcClient; ready: () => boolean; can: Can }) {
  const [systemHealth, setSystemHealth] = createSignal<SystemHealthInfo | null>(null);
  const poll = createPoll({
    load: () => deps.client.call("system.health"),
    apply: (raw) => {
      setSystemHealth(normalizeSystemHealth(raw));
      return POLL_MS;
    },
  });
  createEffect(() => {
    if (!deps.ready()) setSystemHealth(null);
    if (deps.ready() && deps.can("system.health")) void poll.refresh(POLL_MS);
    else poll.stop();
  });
  return systemHealth;
}
