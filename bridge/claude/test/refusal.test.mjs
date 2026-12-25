// A reply that the safeguards of the provider stopped: the CLI must not go on with another model by itself.
import assert from "node:assert/strict";
import test from "node:test";
import { HANG_MS } from "../../test/child.mjs";
import { buildCliArgs } from "../launch-options.mjs";
import { ask, startApi } from "./sdk-fixture.mjs";

const CHOSEN = "claude-opus-5-6";

test("a reply that the safeguards stopped does not move the session to another model", {
  timeout: HANG_MS,
}, async (t) => {
  const asked = new Set();
  const api = await startApi(t, ({ model }) => {
    asked.add(model);
    if (model !== CHOSEN) return;
    return { stop_reason: "refusal", stop_details: { type: "refusal", category: "cyber", explanation: "fixture" } };
  });
  const messages = await ask(t, api, { model: CHOSEN, systemPrompt: "Fixture." });
  assert.deepEqual([...asked], [CHOSEN]);
  // The host knows a block by these words, and tries again in a new window.
  const result = messages.findLast(({ type }) => type === "result");
  assert.equal(result?.is_error, true);
  assert.match(result.result, /safeguards flagged[\s\S]*\[cyber\]/);
});

test("the CLI channel gets the same setting", () => {
  const args = buildCliArgs();
  assert.deepEqual(JSON.parse(args[args.indexOf("--settings") + 1]), { switchModelsOnFlag: false });
  assert.ok(!buildCliArgs({ interactive: true }).includes("--settings"));
});
