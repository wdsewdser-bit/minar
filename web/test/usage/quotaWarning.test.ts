import assert from "node:assert/strict";
import { test } from "node:test";
import { currentQuotaWarning, quotaWarningPlan, quotaWarnings } from "../../src/features/usage/quotaWarning.ts";
import type { CurrentProvider, DurableEvent, QuotaBucketStatus } from "../../src/types.ts";

const HOUR = 3_600_000;
const event = (seq: number, type: string, data: Record<string, unknown>): DurableEvent => ({
  event_id: `e${seq}`,
  stream_id: "s",
  seq: String(seq),
  gseq: String(seq),
  type,
  event_version: 1,
  at_ms: seq * 1000,
  data,
});
const run = (seq: number, backend: string) => event(seq, "run.started", { backend, input_ids: [] });
const high = (seq: number, fields: Record<string, unknown> = {}) =>
  event(seq, "provider.warning", {
    code: "QUOTA_HIGH",
    provider_id: "claude-bridge",
    message: "订阅额度提醒：5 小时额度已用 90.1%，已安排收尾，重置后将自动唤醒。",
    window: "five_hour",
    used_percent: 90.1,
    reset_at_ms: HOUR,
    ...fields,
  });
const child = (seq: number, id: string, state: string, fields: Record<string, unknown> = {}) =>
  event(seq, "provider.warning", {
    code: "QUOTA_CHILD_NOTICE",
    state,
    provider_id: "claude-bridge",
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

test("the latest warning of each provider and window counts", () => {
  const events = [
    run(1, "claude-bridge"),
    high(2),
    high(3, { window: "seven_day", used_percent: 92 }),
    high(4, { provider_id: "chatgpt" }),
    event(5, "provider.warning", { code: "PROVIDER_RETRYING", message: "retry" }),
    high(6, { used_percent: 95 }),
  ];
  assert.deepEqual(
    quotaWarnings(events).map((w) => [w.id, w.providerId, w.window, w.usedPercent]),
    [
      ["e3", "claude-bridge", "seven_day", 92],
      ["e4", "chatgpt", "five_hour", 90.1],
      ["e6", "claude-bridge", "five_hour", 95],
    ],
  );
});

test("a warning goes while the session runs on another provider and comes back with it", () => {
  // The chatgpt warning is about a subagent, so the provider of the session does not matter for it.
  const events = [run(1, "claude-bridge"), high(2), high(3, { provider_id: "chatgpt" })];
  const ids = () => quotaWarnings(events).map((w) => w.id);
  assert.deepEqual(ids(), ["e2", "e3"]);
  events.push(run(4, "agy"));
  assert.deepEqual(ids(), ["e3"]);
  events.push(run(5, "claude-bridge"));
  assert.deepEqual(ids(), ["e2", "e3"]);
});

test("a warning ends with its window and follows newer readings", () => {
  const [warning] = quotaWarnings([high(2)]);
  const at = (nowMs: number, buckets = claude(), current: CurrentProvider | null = null) =>
    currentQuotaWarning(warning, { buckets, current, nowMs });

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

test("a warning finds the reading of a provider with its own name", () => {
  const [warning] = quotaWarnings([high(2, { provider_id: "my-claude" })]);
  const now = { buckets: claude({ used_percent: 95, observed_at_ms: 3000 }), nowMs: 3000 };
  const current: CurrentProvider = {
    provider_id: "my-claude",
    provider_class: "claude-bridge",
    quota_bucket_ids: ["claude:weekly"],
    cache_only: false,
    selection_status: "available",
  };
  assert.deepEqual(currentQuotaWarning(warning, { ...now, current }), { label: "Claude", usedPercent: 95 });
  assert.deepEqual(currentQuotaWarning(warning, { ...now, current: null }), { label: "my-claude", usedPercent: 90.1 });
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
  assert.equal(
    quotaWarningPlan("订阅额度提醒：5 小时额度已用 90.1%，已安排收尾，重置后将自动唤醒。"),
    "已安排收尾，重置后将自动唤醒。",
  );
  assert.equal(quotaWarningPlan("订阅额度提醒：周额度已用 90.0%。"), "");
  const branch = "一个直属分支的5 小时额度已用 91.0%。";
  assert.equal(quotaWarningPlan("订阅额度提醒：" + branch), branch);
});
