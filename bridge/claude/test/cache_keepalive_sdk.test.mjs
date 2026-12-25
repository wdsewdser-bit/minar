import assert from "node:assert/strict";
import { mkdtemp, readdir, readFile, rm } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { query } from "@anthropic-ai/claude-agent-sdk";
import { HANG_MS } from "../../test/child.mjs";
import { listen } from "../../test/listen.mjs";
import { nativeCachePrefix, openCacheCatalog } from "../cache-baseline.mjs";
import { ClaudeBridgeSession } from "../session.mjs";

test("real SDK restores the native system and tools against a loopback model fixture", {
  timeout: HANG_MS,
}, async () => {
  const cwd = await mkdtemp(join(tmpdir(), "keeper-sdk-offline-"));
  const profile = join(cwd, "profile");
  const script = fileURLToPath(new URL("../../mcp/harness-tools.mjs", import.meta.url));
  const model = "claude-haiku-5-5";
  const prompt = "Harness offline cache-restore sentinel. Say OK.";
  const definition = {
    name: "fixture",
    description: "One deterministic cache fixture",
    inputSchema: { type: "object", properties: {}, required: [] },
  };
  const requests = [];
  let phase = "A";
  const api = createServer(async (req, res) => {
    const raw = Buffer.concat(await Array.fromAsync(req));
    if (!req.url.startsWith("/v1/messages")) return res.writeHead(404).end("{}");
    const body = JSON.parse(raw);
    if (body.model !== model) return res.writeHead(403).end("{}");
    requests.push({ phase, body });
    res.writeHead(200, { "content-type": "text/event-stream" });
    const emit = (type, fields) =>
      res.write("event: " + type + "\ndata: " + JSON.stringify({ type, ...fields }) + "\n\n");
    const usage = {
      input_tokens: 2,
      output_tokens: 0,
      cache_read_input_tokens: phase === "B" ? 8000 : 0,
      cache_creation_input_tokens: phase === "A" ? 8000 : 0,
    };
    emit("message_start", {
      message: {
        id: "msg_offline_" + requests.length,
        type: "message",
        role: "assistant",
        model,
        content: [],
        stop_reason: null,
        stop_sequence: null,
        usage,
      },
    });
    emit("content_block_start", { index: 0, content_block: { type: "text", text: "" } });
    emit("content_block_delta", { index: 0, delta: { type: "text_delta", text: "OK" } });
    emit("content_block_stop", { index: 0 });
    emit("message_delta", {
      delta: { stop_reason: "end_turn", stop_sequence: null },
      usage: { ...usage, output_tokens: 1 },
    });
    emit("message_stop", {});
    res.end();
  });
  const hostUrl = await listen(api);
  const old = await openCacheCatalog([definition], [{ name: "harness", always_load: true }], script);
  const env = {
    ...Object.fromEntries(
      Object.keys(process.env)
        .filter((k) => /^(ANTHROPIC|CLAUDE|MCP_)/i.test(k))
        .map((k) => [k, undefined]),
    ),
    CLAUDE_CONFIG_DIR: profile,
    ANTHROPIC_BASE_URL: hostUrl,
    ANTHROPIC_API_KEY: "offline-fixture",
    ANTHROPIC_MODEL: model,
    ANTHROPIC_DEFAULT_HAIKU_MODEL: model,
    ANTHROPIC_DEFAULT_SONNET_MODEL: model,
    ANTHROPIC_DEFAULT_OPUS_MODEL: model,
    NO_PROXY: "127.0.0.1",
    DISABLE_NONESSENTIAL_MODEL_CALLS: "1",
    DISABLE_TELEMETRY: "1",
  };
  const config = {
    channel: "sdk",
    sdkQuery: query,
    selfCheckFn: async () => ({ preferred_transport: "sdk", sdk: { available: true, version: "test" }, warnings: [] }),
  };
  const a = new ClaudeBridgeSession(config),
    b = new ClaudeBridgeSession(config);
  try {
    await a.initialize({ cwd, model, system_prompt: prompt, mcp_servers: old.mcpServers, env });
    await (
      await a.sendTurn({ prompt: "Real baseline. Reply OK.", effort: "low", max_thinking_tokens: 0, poll_quota: false })
    ).completion;
    const sid = a.sessionId,
      projects = join(profile, "projects"),
      files = await readdir(projects, { recursive: true });
    const transcript_path = join(
      projects,
      files.find((x) => x.endsWith(sid + ".jsonl")),
    );
    const recipe = JSON.parse(JSON.stringify(await a.cacheBaseline({ transcript_path })));
    await a.stop();
    const native = await readFile(transcript_path);
    assert.equal(
      (await nativeCachePrefix(transcript_path, sid, model)).fingerprint,
      recipe.transcript_digest,
      "normal bridge shutdown must not change the hashed prefix",
    );
    phase = "B";
    await b.initialize({ cwd, model, session_id: sid, env });
    await b.restoreCacheBaseline({ transcript_path, recipe, mcp_script: script });
    const result = await b.cacheKeepalive();
    assert.deepEqual(await readFile(transcript_path), native);
    const main = requests.filter((x) => x.body.system?.some((x) => x.text === prompt));
    assert.deepEqual(
      main.map((x) => x.phase),
      ["A", "B"],
    );
    assert.deepEqual(main[0].body.tools, main[1].body.tools);
    assert.equal(result.usage.cache_read_input_tokens, 8000);
  } finally {
    await a.stop();
    await b.stop();
    old.close();
    api.closeAllConnections();
    api.close();
    await rm(cwd, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
  }
});
