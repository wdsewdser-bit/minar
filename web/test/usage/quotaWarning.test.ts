import assert from "node:assert/strict";
import { test } from "node:test";
import { currentQuotaWarning, quotaWarningPlan, quotaWarnings } from "../../src/features/usage/quotaWarning.ts";
import type { DurableEvent, QuotaBucketStatus } from "../../src/types.ts";
import { event } from "../helpers/events.ts";

const HOUR = 3_600_000;
const secondEvent = (seq: number, type: string, data: Record<string, unknown>) =>
  event(seq, type, data, { at_ms: seq * 1000 });
const run = (seq: number, backend: string) => secondEvent(seq, "run.started", { backend, input_ids: [] });
const high = (seq: number, fields: Record<string, unknown> = {}) =>
  secondEvent(seq, "provider.warning", {
    code: "QUOTA_HIGH",
    provider_id: "claude-bridge",
    quota_bucket_id: "claude:weekly",
    message: "Subscription: 5-hour quota 90.1% used; the work wraps up now and wakes by itself after the reset.",
    window: "five_hour",
    used_percent: 90.1,
    reset_at_ms: HOUR,
    ...fields,
  });
const child = (seq: number, id: string, state: string, fields: Record<string, unknown> = {}) =>
  secondEvent(seq, "provider.warning", {
    code: "QUOTA_CHILD_NOTICE",
    state,
    provider_id: "claude-bridge",
    quota_bucket_id: "claude:weekly",
    message: "子代理的状态",
    child_id: id,
    child_name: `agent ${id}`,
    window: "five_hour",
    used_percent: 91.5,
    reset_at_ms: HOUR + 2000,
    ...fields,
  });
const claude = (reading?: { used_percent: number; observed_at_ms: number }): Record<string, QuotaBucketStatus> => ({
  "claude:weekly": {
    quota_bucket_id: "claude:weekly",
    provider_id: "claude-bridge",
    label: "Claude",
    windows: [],
    ...(reading ? { five_hour: { ...reading, reset_at_ms: HOUR } } : {}),
  },
});

test("the latest warning of each bucket and window counts", () => {
  const events = [
    run(1, "claude-bridge"),
    high(2),
    high(3, { window: "seven_day", used_percent: 92 }),
    high(4, { provider_id: "agy", quota_bucket_id: "agy:argon" }),
    high(5, { provider_id: "agy", quota_bucket_id: "agy:gemini" }),
    secondEvent(6, "provider.warning", { code: "PROVIDER_RETRYING", message: "retry" }),
    high(7, { used_percent: 95 }),
  ];
  assert.deepEqual(
    quotaWarnings(events).map((w) => [w.id, w.bucketId, w.window, w.usedPercent]),
    [
      ["e3", "claude:weekly", "seven_day", 92],
      ["e4", "agy:argon", "five_hour", 90.1],
      ["e5", "agy:gemini", "five_hour", 90.1],
      ["e7", "claude:weekly", "five_hour", 95],
    ],
  );
});

test("a warning goes while the session runs on another provider and comes back with it", () => {
  // The chatgpt warning is about a subagent, so the provider of the session does not matter for it.
  const events = [
    run(1, "claude-bridge"),
    high(2),
    high(3, { provider_id: "chatgpt", quota_bucket_id: "gpt:subscription" }),
  ];
  const ids = () => quotaWarnings(events).map((w) => w.id);
  assert.deepEqual(ids(), ["e2", "e3"]);
  events.push(run(4, "agy"));
  assert.deepEqual(ids(), ["e3"]);
  events.push(run(5, "claude-bridge"));
  assert.deepEqual(ids(), ["e2", "e3"]);
});

test("a warning ends with its window and follows newer readings", () => {
  const [warning] = quotaWarnings([high(2)]);
  const at = (nowMs: number, buckets = claude()) => currentQuotaWarning(warning, { buckets, nowMs });

  assert.deepEqual(at(HOUR - 1), { label: "Claude", usedPercent: 90.1 });
  assert.equal(at(HOUR), null, "the window was reset");

  const newer = 3000;
  assert.equal(at(newer, claude({ used_percent: 97, observed_at_ms: newer }))?.usedPercent, 97);
  assert.equal(
    at(newer, claude({ used_percent: 12, observed_at_ms: newer })),
    null,
    "another account or an early reset",
  );
  assert.equal(at(newer, claude({ used_percent: 12, observed_at_ms: 1000 }))?.usedPercent, 90.1, "an older reading");
  assert.equal(at(newer, claude({ used_percent: 90, observed_at_ms: newer }))?.usedPercent, 90.1, "only rounding");
});

test("a warning takes its reading from its own bucket", () => {
  const says = (fields: Record<string, unknown>, reading: number) => {
    const [warning] = quotaWarnings([high(2, fields)]);
    return currentQuotaWarning(warning, {
      buckets: claude({ used_percent: reading, observed_at_ms: 3000 }),
      nowMs: 3000,
    });
  };
  assert.deepEqual(
    says({ provider_id: "my-claude" }, 95),
    { label: "Claude", usedPercent: 95 },
    "any name of the provider",
  );
  assert.deepEqual(
    says({ quota_bucket_id: "claude:other" }, 12),
    { label: "claude-bridge", usedPercent: 90.1 },
    "a low reading of another bucket of the provider does not end it",
  );
});

const withChildren = (events: DurableEvent[]) =>
  quotaWarnings(events).map((w) => [w.id, w.usedPercent, w.children.map((c) => `${c.name}: ${c.state}`)]);

test("a warning lists its subagents with the latest state of their notice", () => {
  // The first subagent is reported before the session itself.
  const events = [run(1, "claude-bridge"), child(2, "a", "not_reached"), high(3), child(4, "b", "told")];
  assert.deepEqual(withChildren(events), [["e3", 90.1, ["agent a: not_reached", "agent b: told"]]]);
  events.push(child(5, "a", "told"), child(6, "b", "overdue"));
  assert.deepEqual(withChildren(events), [["e3", 90.1, ["agent a: told", "agent b: overdue"]]]);
  events.push(high(3700, { reset_at_ms: 2 * HOUR }));
  assert.deepEqual(withChildren(events), [["e3700", 90.1, []]], "the next window starts without them");
});

test("a subagent on a quota the session does not use brings the warning with it", () => {
  const events = [run(1, "agy"), child(2, "a", "told"), child(3, "b", "told")];
  assert.deepEqual(withChildren(events), [["e2", 91.5, ["agent a: told", "agent b: told"]]]);
  assert.equal(quotaWarnings(events)[0].message, "");
});

test("the plan leaves out the reading but keeps everything else", () => {
  const [warning] = quotaWarnings([high(2)]);
  assert.equal(quotaWarningPlan(warning.message), "The work wraps up now and wakes by itself after the reset.");
  assert.equal(quotaWarningPlan("Subscription: weekly quota 90.0% used."), "");
  assert.equal(
    quotaWarningPlan("Subscription: a direct branch: weekly quota 90.0% used."),
    "A direct branch: weekly quota 90.0% used.",
  );
});

test("the plan of a warning from before version 1.0 is in Chinese", () => {
  assert.equal(
    quotaWarningPlan("订阅额度提醒：5 小时额度已用 90.1%，已安排收尾，重置后将自动唤醒。"),
    "已安排收尾，重置后将自动唤醒。",
  );
  assert.equal(quotaWarningPlan("订阅额度提醒：周额度已用 90.0%。"), "");
});
