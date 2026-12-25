import assert from "node:assert/strict";
import test from "node:test";
import { selectExpiringQuotaWindow } from "../../src/features/usage/quota.ts";
import { reduceState } from "../../src/state/reducer.ts";
import { createInitialState } from "../../src/state/selectors.ts";
import type { DurableEvent, QuotaBucketStatus } from "../../src/types.ts";

function makeEvt(seq: number, sid: string, type: string, at_ms: number, data: Record<string, unknown>): DurableEvent {
  return {
    event_id: `e${seq}`,
    stream_id: sid,
    seq: String(seq),
    gseq: String(seq),
    type,
    event_version: 1,
    at_ms,
    data,
  };
}

test("selectExpiringQuotaWindow picks short-period bucket and hides when data is missing", () => {
  const nowMs = 1_700_000_000_000;
  const buckets: Record<string, QuotaBucketStatus> = {
    "claude:weekly": {
      quota_bucket_id: "claude:weekly",
      provider_id: "claude-bridge",
      label: "Claude",
      windows: [
        {
          id: "seven_day",
          used_percent: 15,
          reset_at_ms: nowMs + 86_400_000,
          source: "claude:usage",
          observed_at_ms: nowMs,
        },
        {
          id: "five_hour",
          used_percent: 38,
          reset_at_ms: nowMs + 3_600_000,
          source: "claude:usage",
          observed_at_ms: nowMs,
        },
      ],
    },
    "gpt:subscription": {
      quota_bucket_id: "gpt:subscription",
      provider_id: "chatgpt",
      label: "GPT subscription",
      windows: [
        {
          id: "codex-other:5h",
          window_minutes: 300,
          used_percent: 90,
          reset_at_ms: nowMs + 1_800_000,
          source: "chatgpt",
          observed_at_ms: nowMs,
        },
        {
          id: "weekly",
          window_minutes: 10080,
          used_percent: 20,
          reset_at_ms: nowMs + 86_400_000,
          source: "chatgpt",
          observed_at_ms: nowMs,
        },
        {
          id: "5h",
          window_minutes: 300,
          used_percent: 64.4,
          reset_at_ms: nowMs + 7_200_000,
          source: "chatgpt",
          observed_at_ms: nowMs,
        },
      ],
    },
    "agy:gemini": {
      quota_bucket_id: "agy:gemini",
      provider_id: "agy",
      label: "AGY Gemini",
      windows: [{ id: "gemini-5h", used_percent: 25, reset_at_ms: null, source: "agy:/usage", observed_at_ms: nowMs }],
    },
  };

  // Claude picks 5h (62% remaining) over 7d
  const claude = selectExpiringQuotaWindow({
    current: {
      provider_id: "claude",
      provider_class: "claude-bridge",
      quota_bucket_ids: ["claude:weekly"],
      cache_only: false,
      selection_status: "valid",
    },
    buckets,
    nowMs,
  });
  assert.deepEqual(claude, {
    bucketId: "claude:weekly",
    bucketLabel: "Claude",
    windowId: "five_hour",
    windowLabel: "5 hours",
    usedPercent: 38,
    remainingPercent: 62,
    resetAtMs: nowMs + 3_600_000,
    periodMinutes: 300,
  });

  // ChatGPT prefers primary codex 5h over weekly and secondary limit
  const gpt = selectExpiringQuotaWindow({
    current: {
      provider_id: "chatgpt",
      provider_class: "gpt",
      quota_bucket_ids: ["gpt:subscription"],
      cache_only: false,
      selection_status: "valid",
    },
    buckets,
    nowMs,
  });
  assert.equal(gpt?.windowId, "5h");
  assert.equal(gpt?.windowLabel, "5 hours");
  assert.equal(gpt?.remainingPercent, 36);

  // Missing reset_at_ms or custom_api returns null (note hidden)
  assert.equal(
    selectExpiringQuotaWindow({
      current: {
        provider_id: "agy",
        provider_class: "agy",
        quota_bucket_ids: ["agy:gemini"],
        cache_only: false,
        selection_status: "valid",
      },
      buckets,
      nowMs,
    }),
    null,
  );
  assert.equal(
    selectExpiringQuotaWindow({
      current: {
        provider_id: "custom",
        provider_class: "custom_api",
        quota_bucket_ids: [],
        cache_only: true,
        selection_status: "valid",
      },
      buckets,
      nowMs,
    }),
    null,
  );
});

test("ultra syncs from directory and events, and a stale directory sync cannot turn it back on", () => {
  let state = reduceState(createInitialState(), {
    type: "session.directory_synced",
    items: [{ session_id: "u1", seq: "2", last_event_gseq: "2", ultra: true }],
  });
  assert.equal(state.sessions.u1.ultra, true);

  state = reduceState(state, {
    type: "event.received",
    event: makeEvt(3, "u1", "session.changed", 3000, { patch: { ultra: false } }),
  });
  assert.equal(state.sessions.u1.ultra, false);

  state = reduceState(state, {
    type: "session.directory_synced",
    items: [{ session_id: "u1", seq: "2", last_event_gseq: "2", ultra: true }],
  });
  assert.equal(state.sessions.u1.ultra, false);

  state = reduceState(state, {
    type: "event.received",
    event: makeEvt(4, "u2", "session.created", 4000, { ultra: true }),
  });
  assert.equal(state.sessions.u2.ultra, true);
});
