import assert from "node:assert/strict";
import { test } from "node:test";
import { SubagentRefreshGate } from "../../src/features/subagents/subagentPoll.ts";

// W2: 同一会话的子代理列表同时只读一次 / One read of the subagent list per session at a time.
test("the list of one session is read once at a time", () => {
  const gate = new SubagentRefreshGate();
  assert.equal(gate.tryEnter(""), false);
  assert.equal(gate.tryEnter("sess-1"), true);
  assert.equal(gate.tryEnter("sess-1"), false);
  assert.equal(gate.tryEnter("sess-2"), true);
  gate.leave("sess-1");
  assert.equal(gate.tryEnter("sess-1"), true);
});
