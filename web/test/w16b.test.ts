import assert from "node:assert/strict";
import test from "node:test";
import { createInitialState, reduceState, backendNotices } from "../src/stateCore.ts";

test("model pool and tiers are supplied by the server, not a browser model list", () => {
  const initial = createInitialState();
  assert.deepEqual(initial.tiers, []);
  assert.deepEqual(initial.availableModels, []);
  assert.equal("agy:argon" in initial.quotaBuckets, false);
  assert.equal("agy:gemini" in initial.quotaBuckets, true);
});
test("unsupported quota stays silent while other unsupported commands stay visible", () => {
  const initial=createInitialState();
  const next=reduceState(initial,{type:"capability.unsupported",method:"usage.get"});
  assert.deepEqual(next.notices,initial.notices);
  assert.equal(next.connection.unsupportedMethods["usage.get"],true);
  const other=reduceState(initial,{type:"capability.unsupported",method:"turn.send"});
  assert.equal(other.notices.length,initial.notices.length+1);
  const unknown=reduceState(initial,{type:"usage.updated",quotaBuckets:[{quota_bucket_id:"agy:gemini",provider_id:"agy",label:"AGY",windows:[]}],cacheTtlRemainingMs:null,observedAtMs:1});
  assert.deepEqual(unknown.notices,initial.notices);
  assert.deepEqual(unknown.quotaBuckets["agy:gemini"].windows,[]);
});

test("handoff advice survives durable replay and renders both levels", () => {
  const events = ["hint", "urge"].map((level, i) => ({ event_id: String(i), stream_id: "session", seq: String(i+1), gseq: String(i+1), type: "context.handoff_advised", event_version: 1, at_ms: i, data: {level, message: "handoff " + level, current_usage_tokens: i ? 145000 : 110000, effective_limit: 219616} }));
  assert.deepEqual(backendNotices(events), ["handoff hint", "handoff urge"]);
  assert.deepEqual(backendNotices(JSON.parse(JSON.stringify(events))), backendNotices(events));
  assert.deepEqual(backendNotices([]), []);
});
