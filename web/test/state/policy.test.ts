import assert from "node:assert/strict";
import test from "node:test";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";

test("session permission selection persists across created/changed replay", () => {
  let s = createInitialState();
  for (const [n, type, data] of [
    [1, "session.created", { policy_id: "auto_edits" }],
    [2, "session.changed", { patch: { policy_id: "auto_approve" } }],
  ] as const) {
    s = reduceState(s, {
      type: "event.received",
      event: {
        event_id: String(n),
        stream_id: "s",
        seq: String(n),
        gseq: String(n),
        type,
        event_version: 1,
        at_ms: n,
        data,
      },
    });
  }
  assert.equal(s.sessions.s.policyId, "auto_approve");
});
