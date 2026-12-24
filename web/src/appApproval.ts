import { createEffect, createSignal, onCleanup } from "solid-js";
import { approvalBadge, readApprovalInbox } from "./approvalInboxCore.ts";
import type { HarnessRpcClient } from "./rpcCore.ts";

export function createApprovalBadge({
  client,
  ready,
  approvalInboxSupported,
  approvalInboxOpen,
  currentApprovalCount,
}: {
  client: HarnessRpcClient;
  ready: () => boolean;
  approvalInboxSupported: () => boolean;
  approvalInboxOpen: () => boolean;
  currentApprovalCount: () => number;
}) {
  const [pendingBadge, setPendingBadge] = createSignal("");
  // Other sessions are not subscribed. Reread the authoritative inbox only on
  // visible pages, not on every token; skip while the inbox has its own reader.
  createEffect(() => {
    if (!ready() || !approvalInboxSupported()) {
      setPendingBadge("");
      return;
    }
    if (approvalInboxOpen()) return;
    currentApprovalCount();
    let disposed = false,
      busy = false;
    let timer: ReturnType<typeof setTimeout>;
    const refresh = async () => {
      if (disposed || busy || document.hidden) return;
      busy = true;
      let delay = 30_000;
      try {
        const snapshot = await readApprovalInbox(client);
        if (disposed || document.hidden) return;
        delay = Math.max(1000, Math.min(delay, ...snapshot.items.map((i) => i.next_expires_at_ms - snapshot.as_of_ms)));
        setPendingBadge(approvalBadge(snapshot));
      } catch {
        if (!disposed) setPendingBadge("");
      } finally {
        busy = false;
        if (!disposed && !document.hidden) timer = setTimeout(refresh, delay);
      }
    };
    const visible = () => {
      clearTimeout(timer);
      if (!document.hidden) void refresh();
    };
    timer = setTimeout(refresh, 250);
    document.addEventListener("visibilitychange", visible);
    onCleanup(() => {
      disposed = true;
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", visible);
    });
  });

  return { pendingBadge };
}
