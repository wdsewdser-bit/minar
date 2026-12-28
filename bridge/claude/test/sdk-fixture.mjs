// The locked SDK with its real CLI, and an API on this computer that plays the model. Nothing leaves the computer, and the
// key is not a real one.
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { text } from "node:stream/consumers";
import { query } from "@anthropic-ai/claude-agent-sdk";
import { serve } from "../../test/listen.mjs";
import { buildSdkOptions, LEAN_ENV } from "../launch-options.mjs";

/**
 * Starts an API that answers every request with "OK". `onRequest(body, headers)` may return another end of the answer, or
 * the name of a `tool` to call without arguments.
 */
export function startApi(t, onRequest) {
  return serve(t, async (req, res) => {
    const raw = await text(req);
    if (!/^\/v1\/messages(?:\?|$)/.test(req.url)) {
      res.writeHead(404).end("{}");
      return;
    }
    const body = JSON.parse(raw);
    const { tool, ...end } = onRequest(body, req.headers) ?? { stop_reason: "end_turn" };
    const message = { id: "msg_fixture", type: "message", role: "assistant", model: body.model, content: [] };
    const start = { stop_reason: null, stop_sequence: null, usage: { input_tokens: 42, output_tokens: 0 } };
    res.writeHead(200, { "content-type": "text/event-stream" });
    const emit = (type, fields) => res.write(`event: ${type}\ndata: ${JSON.stringify({ type, ...fields })}\n\n`);
    emit("message_start", { message: { ...message, ...start } });
    if (tool) {
      emit("content_block_start", {
        index: 0,
        content_block: { type: "tool_use", id: "toolu_fixture", name: tool, input: {} },
      });
      emit("content_block_delta", { index: 0, delta: { type: "input_json_delta", partial_json: "{}" } });
      end.stop_reason = "tool_use";
    } else {
      emit("content_block_start", { index: 0, content_block: { type: "text", text: "" } });
      emit("content_block_delta", { index: 0, delta: { type: "text_delta", text: "OK" } });
    }
    emit("content_block_stop", { index: 0 });
    emit("message_delta", { delta: { stop_sequence: null, ...end }, usage: { output_tokens: 1 } });
    emit("message_stop", {});
    res.end();
  });
}

/** Asks this API with the options of a turn, without the Claude settings of this computer. Returns the SDK's messages. */
export async function ask(t, api, { env, ...options }) {
  const cwd = mkdtempSync(join(tmpdir(), "harness-sdk-"));
  t.after(() => rmSync(cwd, { force: true, recursive: true, maxRetries: 5, retryDelay: 150 }));
  const inherited = Object.keys(process.env).filter((name) => /^(CLAUDE|ANTHROPIC|MCP_)/i.test(name));
  const abortController = new AbortController();
  t.signal.addEventListener("abort", () => abortController.abort(), { once: true });
  const turn = query({
    prompt: "Local fixture: say OK.",
    options: buildSdkOptions({
      cwd,
      maxThinkingTokens: 0,
      settingSources: [],
      allowedTools: [],
      persistSession: false,
      abortController,
      env: {
        // The Harness sets some of them itself.
        ...Object.fromEntries(inherited.map((name) => [name, LEAN_ENV[name]])),
        CLAUDE_CONFIG_DIR: join(cwd, "config"),
        ANTHROPIC_BASE_URL: api,
        ANTHROPIC_API_KEY: "offline-fixture-not-a-credential",
        NO_PROXY: "127.0.0.1",
        DISABLE_TELEMETRY: "1",
        DISABLE_NONESSENTIAL_MODEL_CALLS: "1",
        ...env,
      },
      ...options,
    }),
  });
  const messages = [];
  try {
    for await (const message of turn) messages.push(message);
  } catch (error) {
    // The SDK also throws the error that the result has told.
    if (!messages.some(({ type }) => type === "result")) throw error;
  } finally {
    turn.close();
  }
  return messages;
}
