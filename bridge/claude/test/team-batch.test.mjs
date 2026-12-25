import assert from "node:assert/strict";
import http from "node:http";
import { test } from "node:test";
import { listen } from "../../test/listen.mjs";
import { ClaudeBridgeSession } from "../session.mjs";

const native = "synthetic-child";
const marker = "[Team updates]\nproducer: cursor contracts are opaque";
const ledger = "Fix the rejected ledger entry.";
const clarification = "Synthetic user clarification.";
const usage = { input_tokens: 5, output_tokens: 2 };
const message = (id, model = "synthetic-test-model") => ({ id, model, role: "assistant", usage, content: [] });
const start = (id, session_id = native, parent_tool_use_id = null, model) => ({
  type: "stream_event",
  session_id,
  parent_tool_use_id,
  event: { type: "message_start", message: message(id, model) },
});
const producing = {
  type: "assistant",
  session_id: native,
  message: { ...message("m1"), content: [{ type: "tool_use", id: "lookup", name: "mcp__harness__lookup", input: {} }] },
};
const batch = { session_id: native, tool_calls: [{ tool_use_id: "lookup", tool_name: "mcp__harness__lookup" }] };
const selfCheckFn = async () => ({
  sdk: { available: true },
  cli: { available: false },
  preferred_transport: "sdk",
  warnings: [],
});

async function exercise(mode) {
  const calls = [],
    ops = [];
  const server = http.createServer(async (req, res) => {
    let raw = "";
    for await (const c of req) raw += c;
    assert.equal(req.headers["x-harness-mcp-token"], "test-only");
    const arg = JSON.parse(raw);
    const team = req.url === "/team";
    (team ? calls : ops).push(arg);
    const reply = team
      ? arg.op === "offer"
        ? { through: 7, text: marker }
        : {}
      : arg.op === "prepare"
        ? mode === "stop"
          ? { budget_exhausted: true }
          : mode === "steered"
            ? { switch: false }
            : { ledger_rejected: ledger }
        : {};
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify(reply));
  });
  const url = await listen(server);
  const mcp_servers = { harness: { env: { HARNESS_MCP_TOKEN: "test-only" } } };
  let queryCount = 0;
  const bridge = new ClaudeBridgeSession({
    selfCheckFn,
    batchTranscriptTimeoutMs: 1,
    sdkQuery: ({ options }) =>
      (async function* () {
        queryCount++;
        yield { type: "system", subtype: "init", session_id: native };
        const hook = options.hooks.PostToolBatch[0].hooks[0];
        yield start("m1");
        if (mode !== "buffered") yield producing;
        if (mode === "steered") await bridge.steer(clarification);
        assert.deepEqual(await hook({ ...batch, agent_id: "internal-sdk-agent" }), {});
        const decision = await hook(batch);
        if (mode === "stop") {
          assert.equal(decision.continue, false);
          assert.equal(calls.length, 0);
        } else {
          assert.equal(
            decision.hookSpecificOutput.additionalContext,
            mode === "ledger" ? ledger + "\n\n" + marker : marker,
          );
          assert.deepEqual(calls, [{ op: "offer" }], "returning from the SDK hook is not a dispatch receipt");
          if (mode === "buffered") {
            yield start("queued-earlier");
            assert.equal(calls.length, 1, "a buffered frame before the producing tool request cannot confirm a send");
            yield producing;
          }
          yield start("m1");
          yield start("side", native, "nested-sdk-tool");
          yield start("other", "different-native");
          yield start("mocked", native, null, "<synthetic>");
          assert.equal(calls.length, 1, "old/foreign/synthetic frames do not confirm delivery");
          if (mode !== "no-next") {
            yield start("m2");
            yield start("m2");
            assert.deepEqual(calls, [{ op: "offer" }, { op: "sent", through: 7 }]);
          }
        }
        yield {
          type: "result",
          subtype: "success",
          session_id: native,
          stop_reason: mode === "stop" ? "tool_use" : "end_turn",
          is_error: false,
          usage,
        };
      })(),
  });
  try {
    await bridge.initialize({ model: "synthetic-test-model" });
    const turn = await bridge.sendTurn({
      prompt: "Synthetic scoped child.",
      poll_quota: false,
      mcp_servers,
      team_updates_endpoint: url + "/team",
      ...(["ledger", "steered", "stop"].includes(mode)
        ? {
            context_handoff: {
              endpoint: url + "/window",
              nonce: "synthetic",
              catalog_id: "synthetic",
            },
          }
        : {}),
    });
    await turn.completion;
    assert.equal(queryCount, 1, "an update did not start an SDK query");
    if (mode === "steered")
      assert.deepEqual(
        ops.filter((x) => x.op === "prepare"),
        [{ op: "prepare", native, messages: [clarification], message_waits: true }],
        "the host decides, and it knows that only this window has the message",
      );
    if (mode === "no-next") assert.deepEqual(calls, [{ op: "offer" }], "result alone is not a send witness");
  } finally {
    await bridge.stop();
    server.closeAllConnections();
    await new Promise((resolve) => server.close(resolve));
  }
}

test("fresh SDK child receives updates without a window controller", () => exercise("no-window"));
test("a message on its way keeps the window, and the child gets its update there", () => exercise("steered"));
test("ledger and team contexts coexist in the same completed batch", () => exercise("ledger"));
test("a stopped batch never offers or commits updates", () => exercise("stop"));
test("no cursor commits when the query ends without another request", () => exercise("no-next"));
test("buffered previous frames are not the next request witness", () => exercise("buffered"));

test("a resident stays idle; the first explicit resume request carries accumulated updates on its native thread", async () => {
  const calls = [],
    queries = [];
  const pending = [];
  const server = http.createServer(async (req, res) => {
    let raw = "";
    for await (const chunk of req) raw += chunk;
    const arg = JSON.parse(raw);
    calls.push(arg);
    res.writeHead(200, { "content-type": "application/json" });
    res.end(
      JSON.stringify(arg.op === "offer_window" && pending.length ? { through: 12, text: pending.join("\n") } : {}),
    );
  });
  const hostUrl = await listen(server);
  const bridge = new ClaudeBridgeSession({
    selfCheckFn,
    sdkQuery: ({ options, prompt }) =>
      (async function* () {
        const input = (await prompt[Symbol.asyncIterator]().next()).value.message.content;
        queries.push({ resume: options.resume, input: JSON.stringify(input) });
        yield { type: "system", subtype: "init", session_id: native };
        if (queries.length === 2) {
          assert.deepEqual(calls, [{ op: "offer_window" }]);
          yield start("nested", native, "side-task");
          yield start("foreign", "different-native");
          yield start("synthetic", native, null, "<synthetic>");
          assert.deepEqual(calls, [{ op: "offer_window" }]);
        }
        yield start("top-" + queries.length);
        yield {
          type: "result",
          subtype: "success",
          session_id: native,
          stop_reason: "end_turn",
          is_error: false,
          usage,
        };
      })(),
  });
  try {
    await bridge.initialize({ model: "synthetic-test-model" });
    const params = {
      poll_quota: false,
      team_updates_endpoint: hostUrl,
      mcp_servers: { harness: { env: { HARNESS_MCP_TOKEN: "test-only" } } },
    };
    await (await bridge.sendTurn({ ...params, prompt: "Initial resident assignment" })).completion;
    pending.push("[Team updates]\nSTANDBY_FACT", "STANDBY_CONTRACT_NOTICE");
    assert.equal(queries.length, 1, "new board rows do not launch a query");
    assert.deepEqual(calls, [], "an idle resident does not poll its inbox");
    await (await bridge.sendTurn({ ...params, prompt: "Next task", team_resume: true })).completion;
    assert.equal(queries.length, 2);
    assert.equal(queries[1].resume, native);
    assert.doesNotMatch(queries[0].input, /STANDBY_/);
    for (const marker of ["STANDBY_FACT", "STANDBY_CONTRACT_NOTICE"]) {
      assert.equal(queries[1].input.split(marker).length - 1, 1);
    }
    assert.deepEqual(calls, [{ op: "offer_window" }, { op: "sent", through: 12 }]);
  } finally {
    await bridge.stop();
    server.closeAllConnections();
    await new Promise((resolve) => server.close(resolve));
  }
});

test("an idle SDK root gets its quota notice on the next first prompt and acknowledges it once", async () => {
  const calls = [],
    prompts = [];
  const notice = "[Team updates]\nQUOTA_NOTICE_FROM_IDLE";
  let pending = false;
  const server = http.createServer(async (req, res) => {
    let raw = "";
    for await (const chunk of req) raw += chunk;
    const arg = JSON.parse(raw);
    calls.push(arg);
    let reply = {};
    if (arg.op === "offer_window" && pending) reply = { through: 19, text: notice };
    if (arg.op === "sent" && arg.through === 19) pending = false;
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify(reply));
  });
  const hostUrl = await listen(server);
  const bridge = new ClaudeBridgeSession({
    selfCheckFn,
    channel: "sdk_harness",
    sdkQuery: ({ prompt }) =>
      (async function* () {
        prompts.push((await prompt[Symbol.asyncIterator]().next()).value.message.content);
        yield { type: "system", subtype: "init", session_id: native };
        if (prompts.length === 2) {
          yield start("nested-root", native, "child-tool");
          assert.equal(pending, true, "a child request is not the root delivery witness");
        }
        yield start("root-" + prompts.length);
        yield {
          type: "result",
          subtype: "success",
          session_id: native,
          stop_reason: "end_turn",
          is_error: false,
          usage,
        };
      })(),
  });
  try {
    await bridge.initialize({ model: "synthetic-test-model" });
    const params = {
      poll_quota: false,
      team_root: true,
      team_updates_endpoint: hostUrl,
      mcp_servers: { harness: { env: { HARNESS_MCP_TOKEN: "test-only" } } },
    };
    await (await bridge.sendTurn({ ...params, prompt: "Before the warning" })).completion;
    const idleCalls = calls.length;
    pending = true;
    assert.equal(prompts.length, 1);
    assert.deepEqual(calls, [{ op: "offer_window" }]);
    await (await bridge.sendTurn({ ...params, prompt: "No tools needed" })).completion;
    assert.equal(JSON.stringify(prompts[1]).split("QUOTA_NOTICE_FROM_IDLE").length - 1, 1);
    assert.deepEqual(calls.slice(idleCalls), [{ op: "offer_window" }, { op: "sent", through: 19 }]);
    await (await bridge.sendTurn({ ...params, prompt: "Another ordinary turn" })).completion;
    assert.equal(prompts.length, 3);
    assert.doesNotMatch(JSON.stringify(prompts[2]), /QUOTA_NOTICE_FROM_IDLE/);
    assert.deepEqual(calls.slice(idleCalls + 2), [{ op: "offer_window" }]);
  } finally {
    await bridge.stop();
    server.closeAllConnections();
    await new Promise((resolve) => server.close(resolve));
  }
});
