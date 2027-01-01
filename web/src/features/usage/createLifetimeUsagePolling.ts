import { createEffect, createSignal, onCleanup, onMount } from "solid-js";
import { visibleTimer } from "../../lib/visibility.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { LifetimeUsage } from "../../types.ts";
import { parseLifetimeUsage } from "./lifetimeUsage.ts";

// The lifetime scan is independent of the three-second quota/live-turn poll.
export function createLifetimeUsagePolling(deps: {
  client: HarnessRpcClient;
  ready: () => boolean;
  sessionId: () => string | null | undefined;
  running: () => boolean;
}) {
  const [value, setValue] = createSignal<LifetimeUsage | null>(null);
  const [loading, setLoading] = createSignal(false);
  let generation = 0;
  let last = 0;
  let disposed = false;
  const refresh = async () => {
    const id = deps.sessionId();
    if (disposed || !id || !deps.ready() || !deps.client.isConnected || loading()) return;
    const current = ++generation;
    const connection = deps.client.initResult;
    setLoading(true);
    last = Date.now();
    try {
      const reply = await deps.client.call("session.get", { session_id: id, include: "lifetime_usage" });
      if (!disposed && generation === current && id === deps.sessionId() && connection === deps.client.initResult) {
        setValue(parseLifetimeUsage(reply.lifetime_usage, id));
      }
    } catch {
      // Preserve the last successful reading for this session.
    } finally {
      if (!disposed && generation === current) setLoading(false);
    }
  };
  createEffect(() => {
    const id = deps.sessionId();
    const ready = deps.ready();
    // Invalidate in-flight reads before accepting data for a different session/connection.
    generation++;
    setValue(null);
    setLoading(false);
    last = 0;
    if (id && ready) queueMicrotask(() => void refresh());
  });
  onMount(() => {
    onCleanup(
      visibleTimer(() => {
        if (Date.now() - last >= (deps.running() ? 30_000 : 60_000)) void refresh();
      }, 5_000),
    );
  });
  onCleanup(() => {
    disposed = true;
    generation++;
  });
  return { value, loading, refresh: () => void refresh() };
}
