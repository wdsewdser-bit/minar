import assert from "node:assert/strict";
import test from "node:test";
import {
  modelChoices,
  modelMismatch,
  modelOptionLabel,
  normalizeTarget,
} from "../src/features/providers/providerStatus.ts";
import type { ProviderStatus } from "../src/rpc/wire.ts";
import { reduceState } from "../src/state/reducer.ts";
import { createInitialState } from "../src/state/selectors.ts";

const p: ProviderStatus = {
  provider_id: "claude-bridge",
  kind: "claude-bridge",
  base_url: "cli://claude",
  api_key_env: "",
  available: true,
  reason: "ready",
  checked_at_ms: 0,
  key_set: true,
  models_source: "sdk",
  models: ["claude-fable-5-1", "claude-haiku-5-5", "claude-fable-5-2"],
  models_supplemental: ["claude-fable-5-2"],
};
test("E5 dropdown uses SDK IDs plus marked known-available IDs without alias rewriting", () => {
  const id = modelChoices(p).find((x) => x === "claude-fable-5-2")!;
  assert(id);
  const selected = normalizeTarget({ provider_id: p.provider_id, model_id: id, default_thinking: "low" }, p);
  const saved = JSON.parse(JSON.stringify(selected));
  assert.equal(saved.model_id, "claude-fable-5-2");
  assert.match(modelOptionLabel(id, p), /Fable 5.2.*列表未收录，按已知可用加入/);
  assert.doesNotMatch(modelOptionLabel("claude-fable-5-1", p), /列表未收录/);
  assert.doesNotMatch(modelOptionLabel(id, { ...p, models_supplemental: [] }), /列表未收录/);
  assert.equal(modelChoices({ ...p, models: [...p.models, id] }).filter((x) => x === id).length, 1);
});
test("E5 actual model mismatch is conspicuous, matching model has no warning and survives event replay", () => {
  let s = createInitialState();
  const event = {
    event_id: "e",
    stream_id: "s",
    seq: "1",
    gseq: "1",
    type: "message.finalized",
    event_version: 1,
    at_ms: 0,
    data: {
      message_id: "a",
      role: "assistant",
      text: "hello",
      selected_model: "claude-haiku-5-5",
      actual_model: "claude-haiku-4-5",
      reasoning: "think",
    },
  };
  s = reduceState(s, { type: "event.received", event });
  const m = s.sessions.s.messages[0];
  assert(modelMismatch(m.selectedModel, m.actualModel));
  assert.equal(m.reasoning, "think");
  assert.equal(modelMismatch("claude-haiku-5-5", "claude-haiku-5-5"), false);
  assert.equal(modelMismatch("haiku", "claude-haiku-5-5"), false);
  assert.equal(modelMismatch("gemini-4-neon", "gemini-4-neon-high"), false);
  assert.equal(modelMismatch("gemini-4-neon", "gemini-4-neon-low"), false);
  assert.equal(modelMismatch("gemini-4-neon-low", "gemini-4-neon-high"), true);
  assert.equal(modelMismatch("gemini-4-neon", "gemini-4-carbon-high"), true);
  assert.equal(modelMismatch(undefined, undefined), false);
});
test("E2 live output keeps thinking separate from text", () => {
  let s = createInitialState();
  s = reduceState(s, {
    type: "stream.snapshot",
    block: { session_id: "s", message_id: "m", rev: "1", text: "", reasoning: "first" },
  });
  s = reduceState(s, {
    type: "stream.snapshot",
    block: { session_id: "s", message_id: "m", rev: "2", text: "answer", reasoning: "first second" },
  });
  assert.equal(s.sessions.s.liveBlocks.m.reasoning, "first second");
  assert.equal(s.sessions.s.liveBlocks.m.text, "answer");
});

import { cacheCountdown } from "../src/features/usage/promptCache.ts";
import { formatQuotaPool } from "../src/features/usage/quota.ts";

test("E3 unavailable quotas explain their cause and cache never presents unknown as 00:00", () => {
  assert.match(cacheCountdown(null), /暂不可用/);
  assert.equal(cacheCountdown(0), "缓存已过期");
  assert.equal(cacheCountdown(61000), "01:01");
  const qb = {
    quota_bucket_id: "agy:gemini",
    provider_id: "agy",
    label: "AGY Gemini",
    windows: [],
    unavailable_reason: "额度查询超时",
  };
  assert.equal(formatQuotaPool(qb), "额度暂不可用（不代表无法对话）：额度查询超时");
});
