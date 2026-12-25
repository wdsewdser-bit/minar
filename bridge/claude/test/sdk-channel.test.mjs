import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { query } from "@anthropic-ai/claude-agent-sdk";
import { HANG_MS } from "../../test/child.mjs";
import { listen } from "../../test/listen.mjs";
import { claudeProcessEnv, SDK, SDK_HARNESS } from "../channel.mjs";
import { buildSdkOptions } from "../launch-options.mjs";
import { checkCliAvailability } from "../selfcheck.mjs";
import { ClaudeBridgeSession } from "../session.mjs";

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
  const root = await mkdtemp(join(tmpdir(), "harness-sdk-entrypoint-"));
  const requests = [];
  const server = createServer(async (req, res) => {
    let raw = "";
    for await (const chunk of req) raw += chunk;
    if (!/^\/v1\/messages(?:\?|$)/.test(req.url)) {
      res.writeHead(404).end("{}");
      return;
    }
    const body = JSON.parse(raw);
    requests.push({
      ua: req.headers["user-agent"],
      header: req.headers.cc_entrypoint ?? req.headers["cc-entrypoint"],
      body,
    });
    res.writeHead(200, { "content-type": "text/event-stream" });
    const emit = (type, fields) =>
      res.write("event: " + type + "\ndata: " + JSON.stringify({ type, ...fields }) + "\n\n");
    emit("message_start", {
      message: {
        id: "msg_entrypoint_fixture",
        type: "message",
        role: "assistant",
        model: "claude-haiku-5-5",
        content: [],
        stop_reason: null,
        stop_sequence: null,
        usage: { input_tokens: 42, output_tokens: 0 },
      },
    });
    emit("content_block_start", { index: 0, content_block: { type: "text", text: "" } });
    emit("content_block_delta", { index: 0, delta: { type: "text_delta", text: "OK" } });
    emit("content_block_stop", { index: 0 });
    emit("message_delta", { delta: { stop_reason: "end_turn", stop_sequence: null }, usage: { output_tokens: 1 } });
    emit("message_stop", {});
    res.end();
  });
  const hostUrl = await listen(server);
  t.after(async () => {
    server.closeAllConnections();
    server.close();
    await rm(root, { force: true, recursive: true, maxRetries: 5, retryDelay: 150 });
  });
  const cleared = Object.fromEntries(
    Object.keys(process.env)
      .filter((key) => /^(CLAUDE|ANTHROPIC|MCP_)/i.test(key))
      .map((key) => [key, undefined]),
  );
  for (const channel of [SDK, SDK_HARNESS]) {
    const abortController = new AbortController();
    t.signal.addEventListener("abort", () => abortController.abort(), { once: true });
    const q = query({
      prompt: "Local fixture: say OK.",
      options: buildSdkOptions({
        channel,
        cwd: root,
        model: "claude-haiku-5-5",
        effort: "low",
        maxThinkingTokens: 0,
        systemPrompt: "Harness sentinel system prompt. Do not change this instruction.",
        settingSources: [],
        tools: ["Read"],
        allowedTools: [],
        persistSession: false,
        abortController,
        env: {
          ...cleared,
          CLAUDE_CONFIG_DIR: join(root, channel),
          ANTHROPIC_BASE_URL: hostUrl,
          ANTHROPIC_API_KEY: "offline-fixture-not-a-credential",
          NO_PROXY: "127.0.0.1",
          DISABLE_TELEMETRY: "1",
          DISABLE_NONESSENTIAL_MODEL_CALLS: "1",
          ...(channel === SDK_HARNESS ? { CLAUDE_CODE_ENTRYPOINT: "inherited-test" } : {}),
        },
      }),
    });
    try {
      const frames = [];
      for await (const frame of q) frames.push(frame);
      assert.ok(
        frames.some((frame) => frame.type === "result" && !frame.is_error),
        JSON.stringify(frames.filter((x) => x.type === "result")),
      );
    } finally {
      q.close();
    }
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
