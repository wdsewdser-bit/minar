import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { compatibilityKeys } from "../../scripts/import-w16d-keys.mjs";
import {
  explainError,
  family,
  modelChoices,
  normalizeTarget,
  type ProviderStatus,
  thinkingChoices,
} from "../src/providerCore.ts";
import { createInitialState, reduceState } from "../src/stateCore.ts";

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
test("W16d key importer reads only compatibility upstreams without config plaintext keys", () => {
  const source =
    'providers:\n    openai-compatibility:\n        - base-url: "http://127.0.0.1:8788/v1"\n          keys:\n            - api-key: "fake-w"\n        - base-url: "https://api.deepseek.com"\n          keys:\n            - api-key: "fake-d"\n        - base-url: "https://api.commandcode.ai/provider/v1"\n          keys:\n            - api-key: "fake-c"\n        - base-url: "https://moyuu.cc/v1"\n          keys:\n            - api-key: "fake-m"\n';
  assert.deepEqual(Object.keys(compatibilityKeys(source)), [
    "HARNESS_KEY_WORKBUDDY",
    "HARNESS_KEY_DEEPSEEK",
    "HARNESS_KEY_COMMAND",
    "HARNESS_KEY_MOYUU",
  ]);
  assert.deepEqual(Object.keys(compatibilityKeys(source, "command")), ["HARNESS_KEY_COMMAND"]);
  assert.deepEqual(Object.keys(compatibilityKeys(source, "workbuddy")), ["HARNESS_KEY_WORKBUDDY"]);
  const script = readFileSync(new URL("../../scripts/import-w16d-keys.mjs", import.meta.url), "utf8");
  assert.match(script, /Object.keys\(keys\)/);
  assert.ok(!script.includes("console.log(keys)"));
});
