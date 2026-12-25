// A reply that the safeguards of the provider stopped: the CLI must not go on with another model by itself.
import assert from "node:assert/strict";
import { mkdtemp, rm } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { query } from "@anthropic-ai/claude-agent-sdk";
import { buildCliArgs, buildSdkOptions } from "../session.mjs";
import { listen } from "./listen.mjs";

const CHOSEN = "claude-opus-5-6";

/** An API on which the chosen model refuses and every other model answers. Tells which models it was asked for. */
async function refusingApi(t) {
  const asked = [];
  const server = createServer(async (req, res) => {
    let raw = "";
    for await (const chunk of req) raw += chunk;
    if (!/^\/v1\/messages(?:\?|$)/.test(req.url)) {
      res.writeHead(404).end("{}");
      return;
    }
    const { model } = JSON.parse(raw);
    asked.push(model);
    const end =
      model === CHOSEN
        ? { stop_reason: "refusal", stop_details: { type: "refusal", category: "cyber", explanation: "fixture" } }
        : { stop_reason: "end_turn" };
    res.writeHead(200, { "content-type": "text/event-stream" });
    const emit = (type, fields) => res.write(`event: ${type}\ndata: ${JSON.stringify({ type, ...fields })}\n\n`);
    const message = { id: "msg_fixture", type: "message", role: "assistant", model, content: [], stop_reason: null };
    emit("message_start", {
      message: { ...message, stop_sequence: null, usage: { input_tokens: 42, output_tokens: 0 } },
    });
    emit("content_block_start", { index: 0, content_block: { type: "text", text: "" } });
    emit("content_block_delta", { index: 0, delta: { type: "text_delta", text: "OK" } });
    emit("content_block_stop", { index: 0 });
    emit("message_delta", { delta: { stop_sequence: null, ...end }, usage: { output_tokens: 1 } });
    emit("message_stop", {});
    res.end();
  });
  const url = await listen(server);
  t.after(() => {
    server.closeAllConnections();
    server.close();
  });
  return { url, asked };
}

test("a reply that the safeguards stopped does not move the session to another model", {
  timeout: 45_000,
}, async (t) => {
  const { url, asked } = await refusingApi(t);
  const root = await mkdtemp(join(tmpdir(), "harness-refusal-"));
  t.after(() => rm(root, { force: true, recursive: true, maxRetries: 5, retryDelay: 150 }));
  const inherited = Object.keys(process.env).filter((key) => /^(CLAUDE|ANTHROPIC|MCP_)/i.test(key));
  const abortController = new AbortController();
  const timer = setTimeout(() => abortController.abort(), 30_000);
  const q = query({
    prompt: "Local fixture: say OK.",
    options: buildSdkOptions({
      cwd: root,
      model: CHOSEN,
      maxThinkingTokens: 0,
      systemPrompt: "Fixture.",
      settingSources: [],
      allowedTools: [],
      persistSession: false,
      abortController,
      env: {
        ...Object.fromEntries(inherited.map((key) => [key, undefined])),
        CLAUDE_CONFIG_DIR: join(root, "config"),
        ANTHROPIC_BASE_URL: url,
        ANTHROPIC_API_KEY: "offline-fixture-not-a-credential",
        NO_PROXY: "127.0.0.1",
        DISABLE_TELEMETRY: "1",
        DISABLE_NONESSENTIAL_MODEL_CALLS: "1",
      },
    }),
  });
  let result;
  try {
    for await (const frame of q) if (frame.type === "result") result = frame;
  } catch {
    // The SDK also throws the error that the result has told.
  } finally {
    clearTimeout(timer);
    q.close();
  }
  assert.deepEqual([...new Set(asked)], [CHOSEN]);
  // The host knows a block by these words, and tries again in a new window.
  assert.equal(result?.is_error, true);
  assert.match(result.result, /safeguards flagged[\s\S]*\[cyber\]/);
});

test("the CLI channel gets the same setting", () => {
  const args = buildCliArgs();
  assert.deepEqual(JSON.parse(args[args.indexOf("--settings") + 1]), { switchModelsOnFlag: false });
  assert.ok(!buildCliArgs({ interactive: true }).includes("--settings"));
});
