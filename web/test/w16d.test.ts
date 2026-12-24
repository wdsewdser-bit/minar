import assert from "node:assert/strict";
import test from "node:test";
import { family, modelChoices, normalizeTarget, thinkingChoices } from "../src/features/providers/providerStatus.ts";
import { explainError } from "../src/lib/errors.ts";
import type { ProviderStatus } from "../src/rpc/wire.ts";
import { reduceState } from "../src/state/reducer.ts";
import { createInitialState } from "../src/state/selectors.ts";

test("DeepSeek sparse advertised effort keeps all five UI choices", () => {
  const p = {
    kind: "anthropic",
    provider_id: "ds",
    thinking_capabilities: { "deepseek-flash": { effort_levels: ["low", "high", "max"] } },
  } as ProviderStatus;
  assert.deepEqual(thinkingChoices(p, "deepseek-flash"), ["off", "low", "medium", "high", "max"]);
});
const agy: ProviderStatus = {
  provider_id: "agy",
  kind: "agy",
  base_url: "cli://agy",
  api_key_env: "",
  models: ["gemini-4-hydrogen-high", "gemini-4-hydrogen-xhigh", "gemini-4-argon-medium"],
  available: true,
  reason: "ready",
  checked_at_ms: 1,
  models_source: "cli",
  key_set: true,
};
test("W16d AGY family and thinking are the only model sources", () => {
  assert.deepEqual(modelChoices(agy), ["gemini-4-hydrogen", "gemini-4-argon"]);
  assert.equal(family("gemini-4-hydrogen-medium"), "gemini-4-hydrogen");
  assert.deepEqual(thinkingChoices(agy, "gemini-4-hydrogen"), ["high", "xhigh", "max"]);
  assert.deepEqual(
    normalizeTarget({ provider_id: "agy", model_id: "gemini-4-hydrogen-medium", default_thinking: "medium" }, agy),
    { provider_id: "agy", model_id: "gemini-4-hydrogen", default_thinking: "high" },
  );
});
test("W16d API thinking capabilities and actionable error summaries", () => {
  assert.deepEqual(thinkingChoices(undefined, "deepseek-v4.1-flash"), ["off", "low", "medium", "high", "max"]);
  assert.ok(!explainError("UNSAFE_REWIND_ANCHOR").includes("UNSAFE"));
  assert.match(explainError("API key missing"), /供应商/);
  assert.match(explainError("REWIND_RECOVERED"), /已恢复/);
});
test("W16d failed and interrupted turns retain immediate user input on replay", () => {
  let s = createInitialState();
  const event = (n: number, type: string, data: Record<string, unknown>, run_id?: string) => ({
    event_id: "e" + n,
    stream_id: "s",
    gseq: String(n),
    seq: String(n),
    type,
    event_version: 1,
    at_ms: n,
    run_id,
    data,
  });
  for (const e of [
    event(1, "input.enqueued", { input_id: "i", message_id: "u", text: "keep this" }),
    event(2, "run.started", {}, "r"),
    event(3, "run.finished", { status: "failed", reason: "API key missing" }, "r"),
    event(4, "message.finalized", { message_id: "a", role: "assistant", text: "", finish: "error" }, "r"),
  ])
    s = reduceState(s, { type: "event.received", event: e });
  assert.equal(s.sessions.s.messages[0].text, "keep this");
  assert.equal(s.sessions.s.messages[1].status, "failed");
  assert.equal(s.sessions.s.messages[1].failureReason, "API key missing");
  s = reduceState(s, {
    type: "event.received",
    event: event(
      5,
      "message.finalized",
      { message_id: "b", role: "assistant", text: "partial", finish: "cancelled" },
      "r2",
    ),
  });
  assert.equal(s.sessions.s.messages[2].status, "cancelled");
});
