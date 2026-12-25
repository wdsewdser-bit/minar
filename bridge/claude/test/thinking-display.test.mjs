import assert from "node:assert/strict";
import test from "node:test";
import { buildCliArgs, buildSdkOptions } from "../launch-options.mjs";

for (const budget of [1024, 4096, 8192, 16384])
  test("public summaries on both transports with budget " + budget, () => {
    const sdk = buildSdkOptions({ model: "haiku", effort: "high", maxThinkingTokens: budget });
    assert.equal(sdk.maxThinkingTokens, budget);
    assert.equal(sdk.extraArgs["thinking-display"], "summarized");
    const args = buildCliArgs({ model: "haiku", effort: "high", maxThinkingTokens: budget });
    assert.equal(args[args.indexOf("--thinking-display") + 1], "summarized");
    assert.equal(args[args.indexOf("--max-thinking-tokens") + 1], String(budget));
  });
test("off remains off and does not request thinking summaries", () => {
  const sdk = buildSdkOptions({ maxThinkingTokens: 0 });
  assert.equal(sdk.maxThinkingTokens, 0);
  assert.equal(sdk.extraArgs["thinking-display"], undefined);
  const args = buildCliArgs({ maxThinkingTokens: 0 });
  assert(!args.includes("--thinking-display"));
  assert.equal(args[args.indexOf("--max-thinking-tokens") + 1], "0");
});
