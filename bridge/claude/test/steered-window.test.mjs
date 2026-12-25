// A message that reaches a running turn, and the change of the context window in the same turn.

import assert from "node:assert/strict";
import http from "node:http";
import { test } from "node:test";
import { listen } from "../../test/listen.mjs";
import { ClaudeBridgeSession } from "../session.mjs";
import { CONTINUATION, selfCheckFn, server, usage } from "./window-fixture.mjs";

const MESSAGE = "Message from the main session: reproduce the finding with a test first.";
const REFUSED = "Context switch cancelled at the tool boundary: a message for you has just arrived.";

/** The window controller of the host, as far as a turn needs it: a request of the model waits for the end of its batch. */
class Host {
  ops = [];
  requested = false;
  planned = false;
  onPrepare = async () => {};

  constructor() {
    this.http = http.createServer(async (req, res) => {
      let raw = "";
      for await (const chunk of req) raw += chunk;
      const args = JSON.parse(raw);
      this.ops.push(args);
      const answer = async () => (await this[args.op]?.(args)) ?? { ok: true };
      const [status, reply] = await answer().then(
        (value) => [200, value],
        (error) => [500, { error: error.message }],
      );
      res.writeHead(status, { "content-type": "application/json" });
      res.end(JSON.stringify(reply));
    });
  }

  async prepare({ native, message_waits }) {
    const requested = this.requested;
    await this.onPrepare();
    this.requested = false;
    if (!requested) return { switch: false };
    if (message_waits) return { switch: false, switch_rejected: REFUSED };
    this.planned = true;
    return { switch: true, token: "proposal", old: native, limit_tokens: 1000, prompt: CONTINUATION };
  }

  complete(args) {
    return this.requested && args.normal ? this.prepare(args) : { ok: true };
  }

  failed() {
    const asked = this.requested || this.planned;
    this.requested = this.planned = false;
    return asked ? { ok: true, switch_rejected: REFUSED } : { ok: true };
  }

  commit() {
    return { committed: true };
  }

  count(op) {
    return this.ops.filter((args) => args.op === op).length;
  }
}

/**
 * Claude. Each window has a list of answers: the tools that the model calls, or the text that ends the turn. Like the
 * command line, it gives the model whatever was pushed in the meantime together with the results of the next batch.
 */
class ScriptedClaude {
  requests = []; // what the model got new with each request
  decisions = []; // what the hook behind each batch said
  windows;
  #opened = 0;

  constructor(windows) {
    this.windows = windows;
  }

  query = async function* (claude, { prompt, options }) {
    const { native, answers } = claude.windows[claude.#opened++];
    const inbox = [];
    void (async () => {
      for await (const pushed of prompt) inbox.push(pushed.message.content);
    })();
    yield { type: "system", subtype: "init", session_id: native };
    for (const [n, answer] of answers.entries()) {
      await new Promise((resolve) => setImmediate(resolve));
      claude.requests.push({ native, resume: options.resume, new: inbox.splice(0) });
      const id = `${native}-${n}`;
      const tool_calls = (answer.tools ?? []).map((name) => ({
        tool_use_id: `${id}-${name}`,
        tool_name: `mcp__harness__${name}`,
      }));
      const content = tool_calls.map((call) => ({
        type: "tool_use",
        id: call.tool_use_id,
        name: call.tool_name,
        input: {},
      }));
      if (!content.length) content.push({ type: "text", text: answer.text });
      const message = { id, model: "synthetic-test-model", usage, content };
      yield { type: "stream_event", session_id: native, event: { type: "message_start", message } };
      yield { type: "assistant", session_id: native, uuid: `uuid-${id}`, message };
      const result = { type: "result", subtype: "success", session_id: native, is_error: false, usage };
      await answer.during?.();
      if (answer.text) return yield { ...result, stop_reason: "end_turn", result: answer.text };
      const results = tool_calls.map((call) => ({ type: "tool_result", tool_use_id: call.tool_use_id, content: "ok" }));
      yield { type: "user", session_id: native, message: { content: results } };
      if (answer.unheard) continue; // the command line did not run the hook
      const decision = await options.hooks.PostToolBatch[0].hooks[0]({ session_id: native, tool_calls });
      claude.decisions.push(decision);
      if (decision.continue === false) return yield { ...result, stop_reason: "tool_use" };
    }
  };
}

/** A child that goes on with an old conversation. `script` gets the bridge and the host and returns the windows. */
async function resumedTurn(t, script) {
  const host = new Host();
  const endpoint = await listen(host.http);
  let claude;
  const events = [];
  const bridge = new ClaudeBridgeSession({
    selfCheckFn,
    batchTranscriptTimeoutMs: 1,
    emitEvent: (event) => events.push(event),
    sdkQuery: (query) => claude.query(claude, query),
  });
  t.after(async () => {
    await bridge.stop();
    host.http.closeAllConnections();
    await new Promise((resolve) => host.http.close(resolve));
  });
  claude = new ScriptedClaude(script({ bridge, host }));
  await bridge.initialize({ model: "synthetic-test-model", session_id: "old" });
  const turn = await bridge.sendTurn({
    turn_id: "second-run",
    prompt: "Go on with your task.",
    streaming_input: true,
    poll_quota: false,
    mcp_servers: server("base"),
    context_handoff: { endpoint, nonce: "private", catalog_id: "sdk", on_resume: true, resume_input_tokens: 10 },
  });
  const summary = await turn.completion;
  return { host, claude, summary, events };
}

const asksForWindow = (host) => ({
  tools: ["ledger_append", "context"],
  during: () => {
    host.requested = true;
  },
});
const GOES_ON = { text: "Context switch requested; continuing in a fresh window from the ledger." };

test("a child that read a message of its parent still gets the window that it asks for later", async (t) => {
  const { claude, summary } = await resumedTurn(t, ({ bridge, host }) => [
    {
      native: "old",
      answers: [
        { tools: ["run_code"], during: () => bridge.steer(MESSAGE) },
        { tools: ["run_code"] },
        asksForWindow(host),
        GOES_ON,
      ],
    },
    { native: "new", answers: [{ text: "DONE" }] },
  ]);
  assert.deepEqual(claude.requests[1].new, [MESSAGE], "the old window read it with the results of its first batch");
  assert.equal(claude.decisions[2].continue, false, "the turn stops at the end of the batch that asked");
  assert.equal(summary.result_text, "DONE", "the new window finished the work");
  assert.deepEqual(
    claude.requests.map((request) => request.native),
    ["old", "old", "old", "new"],
  );
});

const heard = (decision) => decision.hookSpecificOutput?.additionalContext;
const NEW_WINDOW = { native: "new", answers: [{ text: "DONE" }] };

test("a message that comes together with the request is read first, and the model hears why the window stays", async (t) => {
  const { claude, host, summary } = await resumedTurn(t, ({ bridge, host }) => {
    const asks = asksForWindow(host);
    const asksWhileMessageComes = {
      ...asks,
      during() {
        asks.during();
        return bridge.steer(MESSAGE);
      },
    };
    return [{ native: "old", answers: [asksWhileMessageComes, asks, GOES_ON] }, NEW_WINDOW];
  });
  assert.equal(heard(claude.decisions[0]), REFUSED);
  assert.deepEqual(claude.requests[1].new, [MESSAGE]);
  const asked = host.ops.filter((args) => args.op === "prepare");
  assert.deepEqual(
    asked.map(({ message_waits, messages }) => ({ message_waits, messages })),
    [
      { message_waits: true, messages: [MESSAGE] },
      { message_waits: false, messages: [MESSAGE] },
    ],
    "the host gets the message for the next window",
  );
  assert.equal(summary.result_text, "DONE");
});

test("a message that comes while the host plans the next window keeps the turn in the old one", async (t) => {
  const { claude, host, summary } = await resumedTurn(t, ({ bridge, host }) => {
    host.onPrepare = async () => {
      if (host.count("prepare") === 1) await bridge.steer(MESSAGE);
    };
    return [{ native: "old", answers: [asksForWindow(host), asksForWindow(host), GOES_ON] }, NEW_WINDOW];
  });
  assert.equal(host.ops.find((args) => args.op === "failed").message_waits, true);
  assert.equal(heard(claude.decisions[0]), REFUSED);
  assert.deepEqual(claude.requests[1].new, [MESSAGE]);
  assert.equal(summary.result_text, "DONE", "the next request for a window is not refused");
});

test("the model hears that the host could not plan the window it asked for", async (t) => {
  const { claude, summary } = await resumedTurn(t, ({ host }) => {
    host.onPrepare = async () => {
      if (host.count("prepare") === 1) throw new Error("the store is busy");
    };
    return [{ native: "old", answers: [asksForWindow(host), asksForWindow(host), GOES_ON] }, NEW_WINDOW];
  });
  assert.equal(heard(claude.decisions[0]), REFUSED);
  assert.equal(summary.result_text, "DONE");
});

test("a turn does not end while its request for a window has no answer", async (t) => {
  const { claude, summary, events } = await resumedTurn(t, ({ host }) => [
    { native: "old", answers: [{ ...asksForWindow(host), unheard: true }, GOES_ON] },
    NEW_WINDOW,
  ]);
  assert.deepEqual(claude.decisions, []);
  assert.deepEqual(
    claude.requests.map((request) => request.native),
    ["old", "old", "new"],
  );
  assert.equal(summary.result_text, "DONE");
  assert.equal(events.filter((event) => event.event === "window_usage").length, 1, "the old window is paid too");
});

test("a message that comes while the host plans a window at the end of the turn is refused, and the turn goes on", async (t) => {
  let refused;
  const { claude, host, summary } = await resumedTurn(t, ({ bridge, host }) => {
    host.onPrepare = async () => {
      refused = await bridge.steer(MESSAGE).catch((error) => error.code);
    };
    return [{ native: "old", answers: [{ ...asksForWindow(host), unheard: true }, GOES_ON] }, NEW_WINDOW];
  });
  assert.equal(refused, "TURN_IS_ENDING");
  assert.deepEqual(
    claude.requests.map((request) => request.native),
    ["old", "old", "new"],
  );
  assert.equal(summary.result_text, "DONE");
  assert.equal(host.count("failed"), 0);
});

test("the host hears which messages came too late for the model", async (t) => {
  const { claude, host, summary } = await resumedTurn(t, ({ bridge }) => [
    {
      native: "old",
      answers: [
        { tools: ["bash"], during: () => bridge.steer("in time") },
        { text: "DONE", during: () => bridge.steer(MESSAGE) },
      ],
    },
  ]);
  assert.deepEqual(claude.requests[1].new, ["in time"]);
  assert.equal(summary.result_text, "DONE");
  assert.deepEqual(
    host.ops.filter((args) => args.op === "complete").map((args) => args.unread),
    [[MESSAGE]],
  );
});
