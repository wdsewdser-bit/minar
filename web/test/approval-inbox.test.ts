import assert from "node:assert/strict";
import { test } from "node:test";
import { approvalInboxAvailable, readApprovalInbox } from "../src/approvalInboxCore.ts";
import type { HarnessRpcClient } from "../src/rpcCore.ts";

test("explicit capability and both scopes are required for the inbox", () => {
  const method = ["permission.inbox"];
  assert.equal(approvalInboxAvailable(method, {}, ["read", "approve"]), true);
  assert.equal(approvalInboxAvailable(method, {}, ["read"]), false);
  assert.equal(approvalInboxAvailable(method, {}, ["approve"]), false);
  assert.equal(approvalInboxAvailable([], {}, ["read", "approve"]), false);
  assert.equal(approvalInboxAvailable(method, { "permission.inbox": true }, ["read", "approve"]), false);
});

test("inbox lookup only reads the snapshot and does not confuse missing response with empty", async () => {
  const fetch = (reply: unknown) =>
    ({
      call: async (method, params) => {
        assert.equal(method, "permission.inbox");
        assert.deepEqual(params, {});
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

import { approvalBadge } from "../src/approvalInboxCore.ts";

test("badge counts pending decisions, not conversations, and exposes truncated lower bounds", () => {
  const item = (n: number) => ({ pending_count: n, session_id: String(n), title: "", next_expires_at_ms: 200 });
  const snapshot = { items: [item(3), item(5)], truncated: false, as_of_ms: 100 };
  assert.equal(approvalBadge(snapshot), "8");
  assert.equal(approvalBadge({ ...snapshot, truncated: true }), "8+");
  assert.equal(approvalBadge({ ...snapshot, items: [item(120)] }), "99+");
  assert.equal(approvalBadge({ ...snapshot, items: [] }), "");
});
