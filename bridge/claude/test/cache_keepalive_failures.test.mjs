import assert from "node:assert/strict";
import test from "node:test";
import { buildSdkOptions } from "../launch-options.mjs";
import { ClaudeBridgeSession } from "../session.mjs";

const check = async () => ({
  sdk: { available: true, version: "0.3.325", resume_session_at_supported: true },
  cli: { available: false },
  rewind_available: true,
  preferred_transport: "sdk",
  can_tail_strip_thinking: false,
  warnings: [],
});
const sid = "11111111-1111-4111-8111-111111111111";
test("explicit 1h TTL overrides an inherited force-5m environment", () => {
  const opts = buildSdkOptions({ env: { CLAUDE_CODE_PROMPT_CACHE_TTL: "1h", FORCE_PROMPT_CACHING_5M: "1" } });
  assert.equal(opts.env.CLAUDE_CODE_PROMPT_CACHE_TTL, "1h");
  assert.equal(opts.env.FORCE_PROMPT_CACHING_5M, "0");
});
test("API key mode keeps 5m and excludes subscription credentials", () => {
  const saved = process.env.HARNESS_CLAUDE_API_KEY_MODE;
  process.env.HARNESS_CLAUDE_API_KEY_MODE = "1";
  try {
    const env = {
      ANTHROPIC_API_KEY: "offline-example",
      CLAUDE_CODE_OAUTH_TOKEN: "offline-oauth",
      CLAUDE_CODE_PROMPT_CACHE_TTL: "1h",
      FORCE_PROMPT_CACHING_5M: "0",
      ENABLE_PROMPT_CACHING_1H: "1",
      CLAUDE_CODE_ENTRYPOINT: "minar-bench",
    };
    const opts = buildSdkOptions({ env });
    assert.equal(opts.env.ANTHROPIC_API_KEY, "offline-example");
    for (const name of ["CLAUDE_CODE_OAUTH_TOKEN", "ENABLE_PROMPT_CACHING_1H", "CLAUDE_CODE_ENTRYPOINT"])
      assert.ok(!(name in opts.env));
    assert.equal(opts.env.CLAUDE_CODE_PROMPT_CACHE_TTL, "5m");
    assert.equal(opts.env.FORCE_PROMPT_CACHING_5M, "1");
    assert.deepEqual(opts.settingSources, []);
  } finally {
    if (saved === undefined) delete process.env.HARNESS_CLAUDE_API_KEY_MODE;
    else process.env.HARNESS_CLAUDE_API_KEY_MODE = saved;
  }
});
test("truncated fork is metered without retry and failed fork never emits history", async () => {
  let calls = 0,
    fail = false;
  const events = [];
  const s = new ClaudeBridgeSession({
    selfCheckRunner: check,
    emitEvent: (e) => events.push(e),
    sdkQuery: ({ options }) =>
      (async function* () {
        calls++;
        if (options.forkSession) {
          if (fail) throw Error("transport unavailable");
          yield {
            type: "assistant",
            message: {
              content: [{ type: "text", text: "O" }],
              usage: { input_tokens: 1, cache_read_input_tokens: 4096, output_tokens: 1 },
            },
          };
          throw Error("Claude's response exceeded the 4 output token maximum");
        }
        yield { type: "system", subtype: "init", session_id: sid };
        yield { type: "assistant", uuid: "a", session_id: sid, message: { content: [{ type: "text", text: "OK" }] } };
        yield {
          type: "result",
          subtype: "success",
          session_id: sid,
          is_error: false,
          result: "OK",
          total_cost_usd: 1,
          usage: { cache_read_input_tokens: 4096 },
        };
      })(),
  });
  await s.initialize({ cwd: process.cwd(), model: "claude-haiku-5-5" });
  await (await s.sendTurn({ prompt: "real" })).completion;
  const count = events.length;
  const p = await s.cache.keepalive();
  assert.equal(p.output_truncated, true);
  assert.equal(p.usage.cache_read_input_tokens, 4096);
  assert.equal(calls, 2);
  assert.equal(events.length, count);
  fail = true;
  await assert.rejects(s.cache.keepalive(), /transport unavailable/);
  assert.equal(events.length, count);
  assert.equal(s.sessionId, sid);
  await s.stop();
});
