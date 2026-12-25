import assert from "node:assert/strict";
import test from "node:test";
import { HANG_MS } from "../../test/child.mjs";
import { claudeProcessEnv, SDK, SDK_HARNESS } from "../channel.mjs";
import { buildSdkOptions } from "../launch-options.mjs";
import { checkCliAvailability } from "../selfcheck.mjs";
import { ClaudeBridgeSession } from "../session.mjs";
import { ask, startApi } from "./sdk-fixture.mjs";

test("custom SDK channel replaces inherited and per-call values without changing default mode", async () => {
  const input = { Claude_Code_Entrypoint: "other", CLAUDE_CODE_ENTRYPOINT: "inherited", PATH: "p" };
  assert.equal(claudeProcessEnv(input, SDK), input);
  assert.deepEqual(claudeProcessEnv(input, SDK_HARNESS), { PATH: "p", CLAUDE_CODE_ENTRYPOINT: "harness" });
  assert.equal(buildSdkOptions({ channel: SDK_HARNESS, env: input }).env.CLAUDE_CODE_ENTRYPOINT, "harness");
  const seen = [];
  await checkCliAvailability({
    channel: SDK_HARNESS,
    cliExecutable: "C:/fake/claude.exe",
    cliRunner: async (_bin, args, options) => {
      seen.push(options.env.CLAUDE_CODE_ENTRYPOINT);
      return {
        code: 0,
        stdout: args.includes("--version") ? "2.1.332" : "--resume-session-at requires --resume",
        stderr: "",
      };
    },
  });
  assert.deepEqual(seen, ["harness", "harness"]);
});

test("all SDK queries, including a fresh quota sample and a keepalive fork, use the selected label", async () => {
  const calls = [];
  const sid = "11111111-1111-4111-8111-111111111111";
  const s = new ClaudeBridgeSession({
    channel: SDK_HARNESS,
    selfCheckFn: async ({ channel }) => {
      assert.equal(channel, SDK_HARNESS);
      return {
        sdk: { available: true, resume_session_at_supported: true },
        preferred_transport: "sdk",
        rewind_available: true,
      };
    },
    sdkQuery: ({ options }) => {
      calls.push(options);
      const q = (async function* () {
        yield { type: "system", subtype: "init", session_id: sid };
        yield { type: "result", subtype: "success", session_id: sid, result: "OK", is_error: false };
      })();
      q.usage_EXPERIMENTAL_MAY_CHANGE_DO_NOT_RELY_ON_THIS_API_YET = async () => ({});
      q.close = () => {};
      return q;
    },
  });
  try {
    await s.initialize({ env: { CLAUDE_CODE_ENTRYPOINT: "old" } });
    await (await s.sendTurn({ prompt: "fixture", env: { CLAUDE_CODE_ENTRYPOINT: "turn" } })).completion;
    await s.sampleUsage();
    await s.cache.keepalive();
    assert.deepEqual(
      calls.map(({ env }) => env.CLAUDE_CODE_ENTRYPOINT),
      ["harness", "harness", "harness"],
    );
    assert.equal(calls[2].forkSession, true);
  } finally {
    await s.stop();
  }
});

test("SDK sends requested entrypoint to the loopback API and preserves system instructions and tools", {
  timeout: HANG_MS,
}, async (t) => {
  const requests = [];
  const api = await startApi(t, (body, headers) => {
    requests.push({ ua: headers["user-agent"], header: headers.cc_entrypoint ?? headers["cc-entrypoint"], body });
  });
  for (const channel of [SDK, SDK_HARNESS]) {
    const messages = await ask(t, api, {
      channel,
      model: "claude-haiku-5-5",
      effort: "low",
      systemPrompt: "Harness sentinel system prompt. Do not change this instruction.",
      tools: ["Read"],
      env: channel === SDK_HARNESS ? { CLAUDE_CODE_ENTRYPOINT: "inherited-test" } : {},
    });
    const results = messages.filter(({ type }) => type === "result");
    assert.ok(
      results.some((result) => !result.is_error),
      JSON.stringify(results),
    );
  }
  const main = requests.filter(
    (x) =>
      x.body.model === "claude-haiku-5-5" &&
      (x.body.system ?? []).some((block) => block.text?.includes("Harness sentinel system prompt")),
  );
  assert.equal(main.length, 2);
  const billing = (req) =>
    (req.body.system ?? []).find((block) => block.text?.startsWith("x-anthropic-billing-header:"))?.text;
  const system = (req) =>
    (req.body.system ?? []).filter((block) => !block.text?.startsWith("x-anthropic-billing-header:"));
  t.diagnostic(
    JSON.stringify(
      main.map((x) => ({
        cc_entrypoint: x.header ?? billing(x)?.match(/cc_entrypoint=([^; ]+)/)?.[1],
        userAgent: x.ua,
        tools: x.body.tools?.map((y) => y.name),
        system: system(x).map((y) => y.text),
      })),
    ),
  );
  assert.match(billing(main[0]) ?? "", /cc_entrypoint=sdk[^; ]*/);
  assert.match(billing(main[1]) ?? "", /cc_entrypoint=harness(?:;|\s|$)/);
  assert.match(main[1].ua ?? "", /\bharness\b/);
  assert.deepEqual(main[0].body.tools, main[1].body.tools);
  assert.deepEqual(system(main[0]), system(main[1]));
});
