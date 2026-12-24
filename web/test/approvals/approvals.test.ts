import assert from "node:assert/strict";
import { test } from "node:test";
import { readApprovalInbox } from "../../src/features/approvals/approvals.ts";
import type { HarnessRpcClient } from "../../src/rpc/client.ts";

test("inbox lookup only reads the snapshot and does not confuse missing response with empty", async () => {
  const fetch = (reply: unknown) =>
    ({
      call: async (method, params) => {
        assert.equal(method, "permission.inbox");
        assert.equal(params, undefined);
        return reply;
      },
    }) as Pick<HarnessRpcClient, "call">;
  const empty = { as_of_ms: 100, truncated: false, items: [] };
  const nonempty = {
    ...empty,
    items: [{ session_id: "remote", title: "待审批会话", pending_count: 2, next_expires_at_ms: 200 }],
  };
  assert.deepEqual(await readApprovalInbox(fetch(empty)), empty);
  assert.deepEqual(await readApprovalInbox(fetch(nonempty)), nonempty);
  await assert.rejects(readApprovalInbox(fetch(null)), /格式不匹配/);
  await assert.rejects(readApprovalInbox(fetch({ ...empty, items: [null] })), /格式不匹配/);
  await assert.rejects(
    readApprovalInbox(fetch({ ...empty, items: [{ ...nonempty.items[0], pending_count: 0 }] })),
    /格式不匹配/,
  );
});

import { approvalBadge } from "../../src/features/approvals/approvals.ts";

test("badge counts pending decisions, not conversations, and exposes truncated lower bounds", () => {
  const item = (n: number) => ({ pending_count: n, session_id: String(n), title: "", next_expires_at_ms: 200 });
  const snapshot = { items: [item(3), item(5)], truncated: false, as_of_ms: 100 };
  assert.equal(approvalBadge(snapshot), "8");
  assert.equal(approvalBadge({ ...snapshot, truncated: true }), "8+");
  assert.equal(approvalBadge({ ...snapshot, items: [item(120)] }), "99+");
  assert.equal(approvalBadge({ ...snapshot, items: [] }), "");
});
