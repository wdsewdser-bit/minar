// The locked SDK with its real CLI: what the model receives. A server on this computer plays the model and the Harness
// server; it forwards nothing, and the key is not a real one.
import assert from "node:assert/strict";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { PassThrough } from "node:stream";
import { text as readAll } from "node:stream/consumers";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { HANG_MS, readMessages } from "../../test/child.mjs";
import { serve } from "../../test/listen.mjs";
import { createBridgeServer } from "../main.mjs";

const packages = fileURLToPath(new URL("../node_modules/@anthropic-ai/", import.meta.url));
const cliPackage = `claude-agent-sdk-${process.platform}-${process.arch}`;
const cli = join(packages, cliPackage, process.platform === "win32" ? "claude.exe" : "claude");
const options = { skip: !existsSync(cli) && `${cliPackage} is not installed`, timeout: HANG_MS };

const API_KEY = "sk-ant-minar-synthetic-not-a-secret";
const TOKEN = "synthetic-team-mcp";
const CATALOG = "fixture-catalog";
const NONCE = "fixture";
const READ = { name: "read", input: { path: "fixture.txt" } };
const TOOL = "mcp__harness__read";
const TOOL_USE = "toolu_01TESTULTRAMARKER00000001";
const FACT = "MINAR-ULTRA-WIRE-只给下一请求";
const PROMPT = "Use the supplied probe then finish.";
const HANDOFF = "Continue the synthetic work in a new window.";

const count = (value, part) => JSON.stringify(value).split(part).length - 1;

/** The model answers with this call of a tool, or with a text. */
function modelReply(res, model, turn, call) {
  const emit = (event) => res.write(`event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`);
  res.writeHead(200, { "Content-Type": "text/event-stream", "request-id": `req_minar_${turn}` });
  emit({
    type: "message_start",
    message: {
      id: `msg_minar_${turn}`,
      model,
      type: "message",
      role: "assistant",
      content: [],
      stop_reason: null,
      stop_sequence: null,
      usage: { input_tokens: 80, output_tokens: 1 },
    },
  });
  emit({
    type: "content_block_start",
    index: 0,
    content_block: call
      ? { type: "tool_use", id: TOOL_USE.slice(0, -1) + turn, name: "mcp__harness__" + call.name, input: {} }
      : { type: "text", text: "" },
  });
  emit({
    type: "content_block_delta",
    index: 0,
    delta: call
      ? { type: "input_json_delta", partial_json: JSON.stringify(call.input) }
      : { type: "text_delta", text: "complete" },
  });
  emit({ type: "content_block_stop", index: 0 });
  emit({
    type: "message_delta",
    delta: { stop_reason: call ? "tool_use" : "end_turn", stop_sequence: null },
    usage: { output_tokens: 12 },
  });
  emit({ type: "message_stop" });
  res.end();
}

/**
 * Starts the server. `offer` is what a call for team updates gets until the bridge reports one as sent, `onTool` runs
 * while the tool does, `onWindow` answers the calls about a new window. The model makes the `call` in its first `calls`
 * answers, and none with `refusesTitles`. Returns what the server has seen.
 */
async function playServer(t, options) {
  const { offerCall = "offer", offer, onTool, onWindow, refusesTitles = false, call = READ, calls = 1 } = options;
  const seen = { requests: [], refused: 0, teamCalls: [], toolCalls: 0, failures: [] };
  const reply = (res, value, status = 200) =>
    res.writeHead(status, { "Content-Type": "application/json" }).end(JSON.stringify(value));
  const checkAdapter = ({ headers }) => {
    assert.equal(headers["x-harness-mcp-token"], TOKEN);
    assert.equal(headers["x-harness-mcp-catalog"], CATALOG);
  };
  const routes = {
    "POST /team"(req, res, body) {
      assert.equal(req.headers["x-harness-mcp-token"], TOKEN);
      seen.teamCalls.push({ ...body, requests: seen.requests.length });
      const sent = seen.teamCalls.some(({ op }) => op === "sent");
      reply(res, body.op === offerCall && !sent ? offer : {});
    },
    "POST /window"(req, res, body) {
      assert.equal(req.headers["x-harness-window-nonce"], NONCE);
      reply(res, onWindow(body, seen) ?? {});
    },
    "GET /mcp/tool"(req, res) {
      checkAdapter(req);
      const required = Object.keys(call.input);
      const properties = Object.fromEntries(required.map((name) => [name, { type: "string" }]));
      const inputSchema = { type: "object", properties, required };
      reply(res, { tools: [{ name: call.name, description: "Read synthetic fixture", inputSchema }] });
    },
    async "POST /mcp/tool"(req, res, body) {
      checkAdapter(req);
      assert.equal(body.name, call.name);
      assert.deepEqual(body.arguments, call.input);
      seen.toolCalls += 1;
      await onTool?.(req.headers["x-harness-sdk-tool-use-id"]);
      reply(res, { ok: true, output: "tool result fixture" });
    },
    "POST /v1/messages"(req, res, body) {
      assert.equal(req.headers["x-api-key"], API_KEY);
      assert.equal(body.stream, true);
      if (refusesTitles && req.headers["anthropic-beta"].includes("thinking-display-titles")) {
        seen.refused += 1;
        const error = { type: "invalid_request_error", message: "Unexpected value(s) for the `anthropic-beta` header" };
        return reply(res, { type: "error", error }, 400);
      }
      seen.requests.push(body);
      const turn = seen.requests.length;
      assert.ok(turn <= calls + 1, "unexpected model request " + turn);
      modelReply(res, body.model, turn, !refusesTitles && turn <= calls ? call : null);
    },
    "POST /v1/messages/count_tokens"(_req, res) {
      reply(res, { input_tokens: 80 });
    },
  };
  seen.origin = await serve(t, async (req, res) => {
    try {
      const route = routes[`${req.method} ${new URL(req.url, "http://127.0.0.1").pathname}`];
      const body = await readAll(req);
      if (route) await route(req, res, body ? JSON.parse(body) : {});
      else reply(res, { type: "error", error: { type: "not_found_error", message: "not in the script" } }, 404);
    } catch (error) {
      seen.failures.push(error);
      if (!res.headersSent) res.writeHead(500);
      res.end();
    }
  });
  return seen;
}

/** Opens a bridge that knows no other server than this one. */
async function openBridge(t, { origin }) {
  const { query } = await import("@anthropic-ai/claude-agent-sdk");
  const cwd = mkdtempSync(join(tmpdir(), "minar-sdk-wire-"));
  const ownSettings =
    /ANTHROPIC_|CLAUDE_CODE_USE_|CLAUDE_CONFIG_DIR|CLAUDE_CODE_(OAUTH_TOKEN|CUSTOM_OAUTH_URL|PROVIDER_MANAGED_BY_HOST)|_PROXY/i;
  const cleared = Object.keys(process.env).filter((name) => ownSettings.test(name));
  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const output = readMessages(stdout);
  let queries = 0;
  const { session, cleanup } = createBridgeServer({
    stdin,
    stdout,
    sessionOptions: {
      cwd,
      env: {
        ...Object.fromEntries(cleared.map((name) => [name, ""])),
        ANTHROPIC_BASE_URL: origin,
        ANTHROPIC_API_KEY: API_KEY,
        CLAUDE_CONFIG_DIR: join(cwd, "config"),
        DISABLE_TELEMETRY: "1",
        DISABLE_ERROR_REPORTING: "1",
        CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
        ENABLE_TOOL_SEARCH: "false",
        NO_PROXY: "127.0.0.1",
      },
      channel: "sdk",
      cliExecutable: cli,
      sdkQuery(options) {
        queries += 1;
        return query(options);
      },
      selfCheckFn: async () => ({ preferred_transport: "sdk" }),
    },
  });
  t.after(async () => {
    await session.stop();
    cleanup();
    rmSync(cwd, { recursive: true, force: true, maxRetries: 5 });
  });
  await session.initialize();
  return {
    output,
    queries: () => queries,
    startTurn: (params) =>
      session.sendTurn({
        prompt: PROMPT,
        model: "claude-haiku-5-5",
        poll_quota: false,
        team_updates_endpoint: `${origin}/team`,
        mcp_servers: {
          harness: {
            type: "stdio",
            command: process.execPath,
            args: [fileURLToPath(new URL("../../mcp/harness-tools.mjs", import.meta.url))],
            env: {
              HARNESS_MCP_TOKEN: TOKEN,
              HARNESS_MCP_ENDPOINT: `${origin}/mcp/tool`,
              HARNESS_MCP_CATALOG: CATALOG,
              HARNESS_MCP_BUILTINS_ONLY: "true",
              HARNESS_READONLY: "true",
            },
          },
        },
        ...params,
      }),
    /** Sends a request the way the host does and returns the result. */
    async call(op, params) {
      stdin.write(JSON.stringify({ id: op, op, params }) + "\n");
      const { result } = await output.waitFor(({ type, id }) => type === "response" && id === op);
      return result;
    },
  };
}

/** Waits for the end of the turn, checks what these turns have in common, and returns both model requests. */
async function finish(server, bridge, turn, { windows = 1, offerCall = "offer", through = 1 } = {}) {
  const summary = await turn.completion;
  assert.deepEqual(server.failures, []);
  assert.equal(summary.is_error, false);
  assert.equal(bridge.queries(), windows);
  assert.equal(server.toolCalls, 1);
  assert.equal(server.requests.length, 2);
  assert.deepEqual(server.teamCalls, [
    { op: offerCall, requests: 1 },
    { op: "sent", through, requests: 2 },
  ]);

  const [first, second] = server.requests;
  assert.ok(first.tools.some(({ name }) => name === TOOL));
  assert.deepEqual(second.tools, first.tools);
  assert.equal(count(first, FACT), 0);
  assert.equal(count(second.messages, FACT), 1);

  const answers = bridge.output.messages
    .filter(({ event, data }) => event === "stream_message" && data?.type === "stream_event")
    .map(({ data }) => data)
    .filter(({ event }) => event?.type === "message_start" && event.message?.id.startsWith("msg_minar_"));
  assert.deepEqual(
    answers.map(({ event }) => event.message.id),
    ["msg_minar_1", "msg_minar_2"],
  );
  assert.equal(answers[1].session_id, summary.session_id);
  assert.equal(answers[0].session_id === summary.session_id, windows === 1);
  return { first, second };
}

/** Within a window, the fact stands after the tool result and leaves the cached system prompt alone. */
function checkFactFollowsToolResult({ first, second }) {
  assert.deepEqual(second.system, first.system);
  const toolResult = second.messages.findIndex(
    ({ role, content }) =>
      role === "user" &&
      Array.isArray(content) &&
      content.some(({ type, tool_use_id }) => type === "tool_result" && tool_use_id === TOOL_USE),
  );
  assert.ok(toolResult >= 0, "the second request must contain the tool result");
  // Claude 5.5 puts the text of the hook into a message after the one with the tool result.
  assert.equal(count(second.messages.slice(toolResult + 1), FACT), 1);
}

test("the installed packages have the locked version", options, () => {
  const manifest = (name) => JSON.parse(readFileSync(join(packages, name, "package.json"), "utf8"));
  const lock = JSON.parse(readFileSync(new URL("../package-lock.json", import.meta.url), "utf8"));
  const { version } = lock.packages["node_modules/@anthropic-ai/claude-agent-sdk"];
  assert.equal(manifest("claude-agent-sdk").version, version);
  assert.equal(manifest(cliPackage).version, version);
});

test("a fact of the team is in the next request once, after the tool result", options, async (t) => {
  const server = await playServer(t, { offer: { through: 1, text: FACT } });
  const bridge = await openBridge(t, server);
  checkFactFollowsToolResult(await finish(server, bridge, await bridge.startTurn()));
});

test("a provider that refuses titles of the thinking gets the request once more without them", options, async (t) => {
  const server = await playServer(t, { refusesTitles: true });
  const bridge = await openBridge(t, server);
  const ask = async () => {
    const turn = await bridge.startTurn({ model: "claude-opus-5-6", team_updates_endpoint: undefined });
    assert.equal((await turn.completion).is_error, false);
    assert.deepEqual(server.failures, []);
  };
  await ask();
  assert.ok(server.refused > 0);
  assert.equal(bridge.queries(), 2);
  // The host would take the refusal for the end of the turn.
  const answers = bridge.output.messages
    .filter(({ data }) => data?.type === "assistant")
    .map(({ data }) => data.message);
  assert.deepEqual(
    answers.map(({ content }) => content[0].text),
    ["complete"],
  );

  const { refused } = server;
  await ask();
  assert.equal(server.refused, refused, "the next turn must not ask for titles again");
  assert.deepEqual(
    server.requests.map(({ thinking }) => thinking.display),
    ["summarized", "summarized"],
  );
});

/** The bridge moves to a new window after the tool call, with nine facts pending: one more than a page of them holds. */
async function switchWindow(t, { prompt = PROMPT, imageTexts = [] } = {}) {
  const facts = Array.from({ length: 9 }, (_, i) => `synthetic-directed-fact-${i + 1}:`);
  facts[8] += FACT;
  const text = "[Team updates]\n" + facts.join("\n");
  let old;
  let switched = false;
  const server = await playServer(t, {
    offerCall: "offer_window",
    offer: { through: 9, text },
    onWindow({ op, native, first_sdk_request }, { requests }) {
      if (op === "prepare" && !switched) {
        old = native;
        return { switch: true, token: "candidate", prompt: HANDOFF, limit_tokens: 100000, old };
      }
      if (op !== "commit") return;
      assert.notEqual(native, old);
      assert.equal(requests.length, 2, "the new window counts only once its first request was sent");
      const imageBytes = Buffer.byteLength(imageTexts.join(""));
      assert.equal(first_sdk_request.team_bytes, Buffer.byteLength("\n\n" + text));
      assert.equal(first_sdk_request.image_reference_bytes ?? 0, imageBytes);
      assert.equal(first_sdk_request.image_count, imageTexts.length > 0 ? 1 : 0);
      assert.equal(first_sdk_request.text_utf8_bytes, Buffer.byteLength(HANDOFF + "\n\n" + text) + imageBytes);
      switched = true;
      return { committed: true };
    },
  });
  const bridge = await openBridge(t, server);
  const context_handoff = { endpoint: `${server.origin}/window`, nonce: NONCE, catalog_id: CATALOG };
  const turn = await bridge.startTurn({ prompt, context_handoff });
  const requests = await finish(server, bridge, turn, { windows: 2, offerCall: "offer_window", through: 9 });
  const { messages, system } = requests.second;
  assert.equal(switched, true);
  assert.ok(count(messages, HANDOFF) > 0);
  for (const fact of facts) assert.equal(count(messages, fact), 1);
  assert.equal(count(messages, TOOL_USE), 0, "the tool result of the old window is not repeated");
  assert.equal(count(system, FACT), 0, "the facts are not in the cached system prompt");
  return requests;
}

test("a new window gets the pending facts once, in its first request", options, async (t) => {
  await switchWindow(t);
});

test("a new window gets equal images once, with the origin of each", options, async (t) => {
  const image = {
    type: "image",
    source: {
      type: "base64",
      media_type: "image/png",
      data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
    },
  };
  const origins = ["[Image from an earlier message]", "[Earlier tool result: 样例.png]"];
  const references = [
    "[Original image #1]",
    "[Original image #2: same bytes as #1]",
    "[Original image #3: same bytes as #1]",
  ];
  const { first, second } = await switchWindow(t, {
    prompt: [
      { type: "text", text: PROMPT },
      { type: "text", text: origins[0] },
      image,
      { type: "text", text: origins[1] },
      image,
      image,
    ],
    imageTexts: [...origins, ...references],
  });
  const images = ({ messages }) => messages.flatMap(({ content }) => content).filter(({ type }) => type === "image");
  assert.equal(images(first).length, 3);
  assert.equal(images(second).length, 1);
  assert.equal(images(second)[0].source.data, images(first)[0].source.data);
  for (const label of [...origins, ...references]) assert.equal(count(second.messages, label), 1);
});

test(
  "after a rewrite the model reads the results and the word to go on, and the cache knows the rest",
  options,
  async (t) => {
    const picture = { type: "text", text: "synthetic picture" };
    const server = await playServer(t, {
      call: { name: "run_code", input: { code: "synthetic()" } },
      calls: 2,
      onWindow({ op, programs }) {
        if (op !== "draw_programs") return;
        return { programs: programs.map(({ id }) => ({ id, blocks: [picture] })), note: "shown", rules: "" };
      },
    });
    const bridge = await openBridge(t, server);
    const endpoint = `${server.origin}/window`;
    const context_handoff = { endpoint, nonce: NONCE, catalog_id: CATALOG, draw_programs: true };
    const turn = await bridge.startTurn({ context_handoff, team_updates_endpoint: undefined });
    assert.equal((await turn.completion).is_error, false);
    assert.deepEqual(server.failures, []);
    assert.equal(bridge.queries(), 3);

    // The CLI marks the end of each request for the cache, and may send one text without a block around it.
    const plain = ({ role, content }) => {
      const blocks = typeof content === "string" ? [{ type: "text", text: content }] : content;
      return { role, content: blocks.map(({ cache_control, ...block }) => block) };
    };
    const [first, ...later] = server.requests.map(({ messages }) => messages.map(plain));
    assert.equal(later.length, 2);
    let known = first;
    for (const messages of later) {
      assert.deepEqual(messages.slice(0, known.length), known);
      const [called, answered, ...others] = messages.slice(known.length);
      assert.deepEqual([called.role, called.content.map(({ input }) => input)], ["assistant", [{ code: "shown" }]]);
      const [{ content: printed }, ...words] = answered.content;
      assert.deepEqual(printed, [picture, { type: "text", text: "tool result fixture" }]);
      assert.deepEqual([words, others], [[{ type: "text", text: "[harness] Go on." }], []]);
      known = messages;
    }
  },
);

/** A deployment holds the turn between two model requests: when the tool has ended, or while it is still waiting. */
async function holdForDeployment(t, { whileToolWaits }) {
  const deploy_id = 7;
  const turn_id = "synthetic-hot-turn";
  const line = "[deploy 7] switched to synthetic-next; verify.";
  const toolMayEnd = Promise.withResolvers();
  let bridge;
  const server = await playServer(t, {
    offer: { through: 1, text: FACT },
    async onTool(toolUseId) {
      assert.deepEqual(await bridge.call("hot_arm", { deploy_id, turn_id }), { armed: true, turn_id });
      if (!whileToolWaits) return;
      assert.equal(toolUseId, TOOL_USE);
      // The CLI must pass on the end of the message without waiting for the result of the tool.
      await bridge.output.waitFor(
        ({ event, data }) =>
          event === "stream_message" && !data?.parent_tool_use_id && data?.event?.type === "message_stop",
      );
      const { parked } = await bridge.call("hot_park_wait", { deploy_id, tool_use_ids: [toolUseId] });
      assert.equal(parked, true);
      await toolMayEnd.promise;
    },
  });
  bridge = await openBridge(t, server);
  const turn = await bridge.startTurn({ turn_id });

  const parked = await Promise.race([
    bridge.output.waitFor(({ event }) => event === "hot_parked"),
    turn.completion.then(() => {
      throw new Error("the turn ended without being held");
    }),
  ]);
  assert.equal(parked.turn_id, turn.turn_id);
  assert.equal(parked.data.deploy_id, deploy_id);

  assert.equal((await bridge.call("hot_fence", { deploy_id })).fenced, true);
  await bridge.output.waitFor(({ event }) => event === "hot_fence");
  const { lines, messages } = bridge.output;
  const answer = messages.findIndex(({ type, id }) => type === "response" && id === "hot_fence");
  const fence = messages.findIndex(({ event }) => event === "hot_fence");
  assert.ok(fence > answer, "the answer comes before the fence");
  // The keeper passes on the whole line of the answer and holds back what follows. It looks for this beginning.
  assert.ok(lines[fence].startsWith('{"type":"event","event":"hot_fence",'));
  assert.equal(messages[fence].session_id, parked.session_id);
  assert.equal(messages[fence].turn_id, parked.turn_id);
  await delay(100);
  assert.equal(server.requests.length, 1, "no model request while the turn is held");

  assert.equal((await bridge.call("hot_release", { deploy_id, line })).released, true);
  toolMayEnd.resolve();
  const requests = await finish(server, bridge, turn);
  checkFactFollowsToolResult(requests);
  assert.equal(count(requests.first, line), 0);
  assert.equal(count(requests.second.messages, line), 1);
}

test("a deployment holds the turn before its next request", options, async (t) => {
  await holdForDeployment(t, { whileToolWaits: false });
});

test("a deployment holds the turn also while a tool still waits", options, async (t) => {
  await holdForDeployment(t, { whileToolWaits: true });
});
