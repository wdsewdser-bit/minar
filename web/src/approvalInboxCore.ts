import type { HarnessRpcClient } from "./rpcCore.ts";

export const APPROVAL_INBOX_METHOD = "permission.inbox";

export interface InboxSession {
  session_id: string;
  title: string;
  pending_count: number;
  next_expires_at_ms: number;
}

export interface ApprovalInboxSnapshot {
  as_of_ms: number;
  truncated: boolean;
  items: InboxSession[];
}

export function approvalInboxAvailable(
  methods: readonly string[],
  unsupported: Readonly<Record<string, boolean>>,
  scopes: readonly string[],
): boolean {
  return (
    methods.includes(APPROVAL_INBOX_METHOD) &&
    !unsupported[APPROVAL_INBOX_METHOD] &&
    scopes.includes("read") &&
    scopes.includes("approve")
  );
}

export async function readApprovalInbox(client: Pick<HarnessRpcClient, "call">): Promise<ApprovalInboxSnapshot> {
  const result = await client.call<ApprovalInboxSnapshot>(APPROVAL_INBOX_METHOD, {});
  if (
    !Array.isArray(result?.items) ||
    !Number.isFinite(result.as_of_ms) ||
    typeof result.truncated !== "boolean" ||
    result.items.some(
      (item) =>
        !item?.session_id ||
        typeof item.title !== "string" ||
        !Number.isSafeInteger(item.pending_count) ||
        item.pending_count <= 0 ||
        !Number.isFinite(item.next_expires_at_ms),
    )
  ) {
    throw new Error("待审批列表格式不匹配");
  }
  return result;
}

// A truncated snapshot reports a lower bound; never present it as a global total.
export function approvalBadge(snapshot: ApprovalInboxSnapshot): string {
  const total = snapshot.items.reduce((count, item) => count + item.pending_count, 0);
  if (!total) return "";
  return total > 99 ? "99+" : String(total) + (snapshot.truncated ? "+" : "");
}
