import { createEffect, createMemo, createSignal, onCleanup } from "solid-js";
import type { Can } from "../../rpc/can.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { InboxSession } from "../../rpc/wire.ts";
import type { AuthSessionInfo } from "../../types.ts";
import { approvalBadge, readApprovalInbox } from "./approvals.ts";

/** The requests for approval of all sessions: their number, and the dialog that lists them. */
export function createApprovalInbox(deps: {
  client: HarnessRpcClient;
  authSession: () => AuthSessionInfo | null;
  ready: () => boolean;
  can: Can;
  /** The requests of the open session. */
  pendingPermissions: () => readonly unknown[];
  openSession: (sessionId: string, title: string) => void;
}) {
  const { client, authSession, ready, can } = deps;
  const [approvalInboxOpen, setApprovalInboxOpen] = createSignal(false);
  const [pendingBadge, setPendingBadge] = createSignal("");
  const approvalInboxSupported = () => can("permission.inbox", "read", "approve");
  const currentApprovalCount = createMemo(() => deps.pendingPermissions().length);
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

  createEffect(() => {
    if (!authSession() || (ready() && !approvalInboxSupported())) setApprovalInboxOpen(false);
  });

  return {
    approvalInboxOpen,
    setApprovalInboxOpen,
    approvalInboxSupported,
    pendingBadge,
    openInboxSession: (item: InboxSession) => {
      if (ready() && approvalInboxSupported()) deps.openSession(item.session_id, item.title);
    },
  };
}
