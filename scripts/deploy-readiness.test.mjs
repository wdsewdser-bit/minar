import assert from "node:assert/strict";
import test from "node:test";
import { waitForClaude } from "./deploy-readiness.mjs";

test("strict Claude smoke waits for bridge self-check even after catalog success", async () => {
  const events = [];
  const rows = [
    { available: false, claude_self_check: null },
    { available: true, claude_self_check: null },
    { available: true, claude_self_check: true },
  ];
  await waitForClaude(
    async (method) => {
      events.push(method);
      return {
        items: [
          { kind: "chatgpt", available: true },
          { kind: "claude-bridge", ...rows.shift() },
        ],
      };
    },
    async (ms) => events.push(ms),
  );
  assert.deepEqual(events, ["provider.list", 500, "provider.list", 500, "provider.list"]);
});
test("strict Claude smoke rejects missing, older, degraded, and indefinitely pending providers", async () => {
  const probe = (items) =>
    waitForClaude(
      async () => ({ items }),
      async () => {},
    );
  await assert.rejects(probe([]), /No Claude/);
  await assert.rejects(probe([{ kind: "claude-bridge", available: true }]), /does not report/);
  await assert.rejects(probe([{ kind: "claude", available: true, claude_self_check: false }]), /failed/);
  await assert.rejects(probe([{ kind: "claude", available: true, claude_self_check: null }]), /40s/);
  await assert.rejects(probe([{ kind: "claude", available: false, claude_self_check: true }]), /40s/);
});
