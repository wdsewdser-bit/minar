import assert from "node:assert/strict";
import test from "node:test";
import { HANG_MS } from "../../test/child.mjs";
import { INTERACTIVE } from "../channel.mjs";
import { buildCliArgs, buildSdkOptions } from "../launch-options.mjs";
import { ask, startApi } from "./sdk-fixture.mjs";

const SILENT = "claude-opus-5-6"; // sends its summary only when the thought is over
const TITLES = { type: "adaptive", display: "titles" };
const TITLES_BETA = "thinking-display-titles-2026-12-01";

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

/** What the two variables of Claude Code hold for a turn with these options, when the user has set `env`. */
function variables(options, env = {}) {
  const none = { ANTHROPIC_BETAS: "", CLAUDE_CODE_EXTRA_BODY: "", CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS: "" };
  const { env: sent } = buildSdkOptions({ model: SILENT, ...options, env: { ...none, ...env } });
  return { betas: sent.ANTHROPIC_BETAS, body: sent.CLAUDE_CODE_EXTRA_BODY };
}

test("models that think in silence are asked for titles, with any budget", () => {
  for (const model of [SILENT, SILENT + "[1m]", "claude-sonnet-5-6", "opus", "sonnet"])
    for (const maxThinkingTokens of [undefined, 1024, 16384]) {
      const { betas, body } = variables({ model, maxThinkingTokens });
      assert.deepEqual([betas, body && JSON.parse(body)], [TITLES_BETA, { thinking: TITLES }], model);
    }
});

test("every other turn keeps its summaries", () => {
  const others = [
    { model: "claude-opus-5-5" },
    { model: "haiku" },
    { maxThinkingTokens: 0 },
    { channel: INTERACTIVE },
    { titles: false },
  ];
  for (const options of others) assert.deepEqual(variables(options), { betas: "", body: "" }, JSON.stringify(options));
});

test("titles leave what the user has set in the same variables", () => {
  const joined = variables({}, { ANTHROPIC_BETAS: "own-beta", CLAUDE_CODE_EXTRA_BODY: '{"service_tier":"auto"}' });
  assert.equal(joined.betas, "own-beta," + TITLES_BETA);
  assert.deepEqual(JSON.parse(joined.body), { service_tier: "auto", thinking: TITLES });

  const own = '{"thinking":{"type":"adaptive","display":"summarized"}}';
  assert.deepEqual(variables({}, { CLAUDE_CODE_EXTRA_BODY: own }), { betas: "", body: own });
  assert.deepEqual(variables({}, { CLAUDE_CODE_EXTRA_BODY: "{" }), { betas: "", body: "{" });
  assert.deepEqual(variables({}, { CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS: "1" }), { betas: "", body: "" });
});

test("Claude Code asks the provider for titles, and for nothing else", { timeout: HANG_MS }, async (t) => {
  const requests = [];
  const api = await startApi(t, ({ thinking }, headers) => {
    requests.push({ thinking, betas: headers["anthropic-beta"].split(",") });
  });
  // The Harness sends a level as an effort and a budget: thinking_level_to_bridge_params of the crate providers.
  await ask(t, api, { model: SILENT, effort: "high", maxThinkingTokens: 8192 });
  assert.deepEqual(
    requests.map(({ thinking }) => thinking),
    [TITLES],
    "the turn alone, without requests for a name of the session",
  );
  assert.ok(requests[0].betas.includes(TITLES_BETA), String(requests[0].betas));
});
