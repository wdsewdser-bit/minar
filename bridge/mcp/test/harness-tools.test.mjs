import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import http from "node:http";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { HANG_MS, startNode } from "../../test/child.mjs";
import { serve } from "../../test/listen.mjs";

const baseline = JSON.parse(await readFile(new URL("../fixtures/tools-list-no-catalog.json", import.meta.url), "utf8"));

test("notifications/cancelled closes the pending MCP HTTP call without responding", { timeout: HANG_MS }, async (t) => {
  const { createMcpHandler } = await import("../harness-tools.mjs");
  let received, closed;
  const started = new Promise((resolve) => {
    received = resolve;
  });
  const disconnected = new Promise((resolve) => {
    closed = resolve;
  });
  const origin = await serve(t, (req, res) => {
    res.once("close", closed);
    req.resume();
    received();
  });
  const handle = createMcpHandler({
    HARNESS_MCP_ENDPOINT: origin,
    HARNESS_MCP_TOKEN: "test",
  });
  const call = handle({ id: 1, method: "tools/call", params: { name: "slow" } });
  await started;
  assert.equal(await handle({ method: "notifications/cancelled", params: { requestId: 1 } }), null);
  assert.equal(await call, null);
  await disconnected;
});

test("baseline rationale is optional and has no minimum length", () => {
  for (const tool of baseline.result.tools) {
    // JSON Schema permits omitting required (the same as an empty list).
    const { required = [] } = tool.inputSchema;
    assert.ok(Array.isArray(required), tool.name);
    assert.ok(!required.includes("rationale"), tool.name);
    assert.equal(tool.inputSchema.properties.rationale?.minLength, undefined);
  }
});

test("report_blocker requires summary and has an optional blocker kind", () => {
  const blocker = baseline.result.tools.find((tool) => tool.name === "report_blocker");
  assert.ok(blocker);
  assert.deepEqual(blocker.inputSchema.required, ["summary"]);
  assert.equal(blocker.inputSchema.properties.summary.type, "string");
  assert.deepEqual(blocker.inputSchema.properties.kind.enum, ["missing_input", "broken_tool", "environment", "other"]);
  assert.equal(blocker.inputSchema.additionalProperties, false);
});

test("report_safety_block requires a reason", () => {
  const tool = baseline.result.tools.find((t) => t.name === "report_safety_block");
  assert.ok(tool);
  assert.deepEqual(tool.inputSchema.required, ["reason"]);
  assert.equal(tool.inputSchema.properties.reason.type, "string");
  assert.equal(tool.inputSchema.additionalProperties, false);
});

/** A stand-in for the server that hands out the tool catalog. Returns the environment of an adapter that asks it. */
async function catalogServer(t, handler) {
  const origin = await serve(t, (req, res) => {
    const { status = 200, body } = handler(req);
    res.writeHead(status, { "Content-Type": "application/json" });
    res.end(JSON.stringify(body));
  });
  return { HARNESS_MCP_ENDPOINT: origin + "/mcp/tool", HARNESS_MCP_TOKEN: "test" };
}

const SERVER_PATH = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../harness-tools.mjs");

/** Starts the real adapter without the settings of the environment that runs the tests. */
function startAdapter(t, env = {}) {
  const inherited = Object.entries(process.env).filter(([name]) => !name.startsWith("HARNESS_MCP_"));
  return startNode(t, [SERVER_PATH], { ...Object.fromEntries(inherited), ...env });
}

/** An MCP client of the real adapter. */
function startClient(t, env) {
  const adapter = startAdapter(t, env);
  let nextId = 1;
  const call = (method, params = {}) => {
    const id = nextId++;
    adapter.send({ jsonrpc: "2.0", id, method, params });
    return adapter.waitFor((message) => message.id === id);
  };
  const notify = (method, params = {}) => adapter.send({ jsonrpc: "2.0", method, params });
  return { call, notify, lines: adapter.lines };
}

test("initialize succeeds, but discovery and calls fail when env vars are absent", async (t) => {
  const client = startClient(t);
  const init = await client.call("initialize", { protocolVersion: "2024-11-05" });
  assert.equal(init.result.protocolVersion, "2024-11-05");
  assert.equal(init.result.serverInfo.name, "harness-tools");
  client.notify("notifications/initialized");

  const list = await client.call("tools/list");
  assert.equal(list.error.code, -32603);
  assert.match(list.error.message, /HARNESS_MCP_UNAVAILABLE/);
  assert.equal(list.result, undefined);

  const callRes = await client.call("tools/call", { name: "read", arguments: { path: "a.txt" } });
  assert.equal(callRes.result.isError, true);
  assert.match(callRes.result.content[0].text, /HARNESS_MCP_UNAVAILABLE/);
});

test("tools/list with no pinned catalog matches the baseline bytes", async (t) => {
  const mock = await catalogServer(t, (req) => {
    assert.equal(req.method, "GET");
    assert.equal(req.url, "/mcp/tool");
    assert.equal(req.headers["x-harness-mcp-token"], "test");
    assert.equal(req.headers["x-harness-mcp-catalog"], undefined);
    return { body: baseline.result };
  });
  const client = startClient(t, mock);
  await client.call("tools/list");
  assert.deepEqual(client.lines, [JSON.stringify(baseline)]);
});

test("pinned catalog is authoritative, including readonly scope and rationale", async (t) => {
  const required = {
    ...baseline.result.tools.find((t) => t.name === "read"),
    inputSchema: {
      type: "object",
      properties: { path: { type: "string" }, rationale: { type: "string", minLength: 15 } },
      required: ["path", "rationale"],
    },
  };
  const run = {
    name: "run_code",
    description: "Only h.read is available in this fixture.",
    inputSchema: { type: "object", properties: { code: { type: "string" } }, required: ["code"] },
  };
  const external = { name: "mcp__fake__echo", description: "Echo", inputSchema: { type: "object" } };
  const mock = await catalogServer(t, (req) => {
    assert.equal(req.method, "GET");
    const id = req.headers["x-harness-mcp-catalog"];
    if (id === "readonly") return { body: { tools: [required, run] } };
    if (id === "mixed") return { body: { tools: [required, run, external] } };
    if (id === "invalid") return { body: { tools: {} } };
    return { status: 404, body: { output: "MCP_CATALOG_NOT_FOUND" } };
  });
  const cases = [
    ["readonly", { HARNESS_READONLY: "true", HARNESS_RATIONALE_REQUIRED: "false" }, [required, run]],
    ["mixed", { HARNESS_MCP_BUILTINS_ONLY: "true" }, [required, run]],
    ["mixed", { HARNESS_MCP_BUILTINS_ONLY: "true", HARNESS_MCP_SERVER: "fake" }, [{ ...external, name: "echo" }]],
  ];
  for (const [id, flags, expected] of cases) {
    const client = startClient(t, { ...mock, ...flags, HARNESS_MCP_CATALOG: id });
    assert.deepEqual((await client.call("tools/list")).result.tools, expected);
  }
  for (const [id, error] of [
    ["missing", /MCP_HTTP_404.*MCP_CATALOG_NOT_FOUND/],
    ["invalid", /MCP_INVALID_CATALOG/],
  ]) {
    const client = startClient(t, { ...mock, HARNESS_MCP_CATALOG: id });
    assert.match((await client.call("tools/list")).error.message, error);
  }
});

test("tools/list exposes browser plus classic tools when env vars are set and tools/call forwards to loopback", async (t) => {
  const received = [];
  let releasePending = null;
  const origin = await serve(t, async (req, res) => {
    if (req.method === "GET") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify(baseline.result));
      return;
    }
    const chunks = [];
    for await (const c of req) chunks.push(c);
    const body = JSON.parse(Buffer.concat(chunks).toString("utf8"));
    received.push({ token: req.headers["x-harness-mcp-token"], url: req.url, body });

    if (req.headers["x-harness-mcp-token"] !== "tok-secret-1") {
      res.writeHead(401, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ ok: false, output: "UNAUTHORIZED", is_error: true }));
      return;
    }
    if (body.name === "write" && body.arguments?.path === "blocked.txt") {
      // Simulate pending permission wait before returning rejection.
      await new Promise((resolve) => {
        releasePending = resolve;
        setTimeout(resolve, 150);
      });
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ ok: false, output: "PERMISSION_DENIED: 'write' was not approved", is_error: true }));
      return;
    }
    if (body.name === "read") {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify({ ok: true, output: '{"content":"hello"}', is_error: false }));
      return;
    }
    res.writeHead(500, { "Content-Type": "application/json" });
    res.end(JSON.stringify({ ok: false, output: "boom", is_error: true }));
  });

  const client = startClient(t, {
    HARNESS_MCP_ENDPOINT: origin + "/mcp/tool",
    HARNESS_MCP_TOKEN: "tok-secret-1",
  });

  const list = await client.call("tools/list");
  const names = list.result.tools.map((t) => t.name);
  assert.deepEqual(names, [
    "read",
    "edit",
    "write",
    "grep",
    "bash",
    "subagent",
    "glob",
    "report_blocker",
    "report_safety_block",
    "browser",
    "run_code",
    "report",
  ]);

  const readRes = await client.call("tools/call", { name: "read", arguments: { path: "a.txt" } });
  assert.equal(readRes.result.isError, false);
  assert.equal(readRes.result.content[0].text, '{"content":"hello"}');

  const deniedRes = await client.call("tools/call", {
    name: "write",
    arguments: { path: "blocked.txt", content: "x" },
  });
  assert.ok(releasePending !== null);
  assert.equal(deniedRes.result.isError, true);
  assert.match(deniedRes.result.content[0].text, /PERMISSION_DENIED/);

  const errRes = await client.call("tools/call", { name: "bash", arguments: { cmd: "echo hi" } });
  assert.equal(errRes.result.isError, true);
  assert.match(errRes.result.content[0].text, /MCP_HTTP_500/);

  assert.equal(received.length, 3);
  assert.equal(received[0].token, "tok-secret-1");
  assert.equal(received[0].url, "/mcp/tool");
  assert.equal(received[0].body.name, "read");
});

test("tools/call handles unreachable endpoint cleanly with isError=true", async (t) => {
  const client = startClient(t, {
    HARNESS_MCP_ENDPOINT: "http://127.0.0.1:1/mcp/tool",
    HARNESS_MCP_TOKEN: "tok-x",
    HARNESS_MCP_HANDOFF_TIMEOUT_MS: "1",
  });
  const list = await client.call("tools/list");
  assert.match(list.error.message, /MCP_TRANSPORT_ERROR/);
  assert.equal(list.result, undefined);
  const res = await client.call("tools/call", { name: "read", arguments: { path: "a.txt" } });
  assert.equal(res.result.isError, true);
  assert.match(res.result.content[0].text, /MCP_TRANSPORT_ERROR/);
});

test("hot handoff resends only after keeper verdict; JSON-RPC id is not the key", async (t) => {
  const { randomUUID } = await import("node:crypto");
  const { default: net } = await import("node:net");
  const { tmpdir } = await import("node:os");
  const { forwardToolCall } = await import("../harness-tools.mjs");
  const fixture = "minar-mcp-" + randomUUID();
  const address = process.platform === "win32" ? "\\\\.\\pipe\\" + fixture : path.join(tmpdir(), fixture);
  let status = "switched",
    polls = 0,
    disposition = "reattach";
  const keeper = net.createServer((s) =>
    s.once("data", (chunk) => {
      assert.deepEqual(JSON.parse(chunk), { op: "keeper_status", deploy_id: 42 });
      s.end(
        JSON.stringify({ ok: true, status: { status: ++polls === 1 ? "queued" : status, reason: "both failed" } }) +
          "\n",
      );
    }),
  );
  // Keeper and brain use different sockets. This synthetic peer exercises the real
  // line protocol over a loopback stream; the CLI e2e uses a real named pipe.
  await new Promise((resolve, reject) => keeper.once("error", reject).listen(0, "127.0.0.1", resolve));
  const connect = net.createConnection;
  t.mock.method(net, "createConnection", function (endpoint, ...rest) {
    return endpoint === address
      ? connect.call(this, keeper.address().port, "127.0.0.1")
      : connect.call(this, endpoint, ...rest);
  });
  t.after(() => new Promise((resolve) => keeper.close(resolve)));
  let seen = [];
  const calls = http.createServer(async (req, res) => {
    let body = "";
    for await (const chunk of req) body += chunk;
    seen.push({
      key: req.headers["x-harness-mcp-call-key"],
      reattach: req.headers["x-harness-mcp-reattach"],
      sdk: req.headers["x-harness-sdk-tool-use-id"],
      body,
    });
    if (status === "reset") {
      req.socket.destroy();
      return;
    }
    res.end(
      JSON.stringify(
        seen.length === 1
          ? { handoff: { resend: disposition, keeper: address, deploy_id: 42 } }
          : {
              ok: true,
              content: [
                { type: "text", text: "one result" },
                { type: "text", text: "[#12]" },
              ],
            },
      ),
    );
  });
  await new Promise((resolve) => calls.listen(0, "127.0.0.1", resolve));
  t.after(() => new Promise((resolve) => calls.close(resolve)));
  const invoke = () =>
    forwardToolCall(
      "http://127.0.0.1:" + calls.address().port,
      "test",
      { name: "edit", arguments: { path: "fixture.txt" }, call_id: "1" },
      "catalog",
      "toolu_synthetic",
    );
  const success = await invoke();
  assert.deepEqual(success, {
    content: [
      { type: "text", text: "one result" },
      { type: "text", text: "[#12]" },
    ],
    isError: false,
  });
  assert.equal(seen.length, 2);
  assert.match(seen[0].key, /^[0-9a-f-]{36}$/);
  assert.deepEqual(seen[1], { ...seen[0], reattach: "1" });
  assert.equal(seen[1].sdk, "toolu_synthetic");
  const first = seen[0].key;
  status = "not_switched";
  disposition = "not_started";
  seen = [];
  assert.equal((await invoke()).isError, false);
  assert.equal(seen.length, 2);
  assert.notEqual(seen[0].key, first);
  assert.deepEqual(seen[1], seen[0]); // old release readmits a never-started invocation
  status = "recovery_failed";
  seen = [];
  const terminal = await invoke();
  assert.equal(terminal.isError, true);
  assert.match(terminal.content[0].text, /HOT_RECOVERY_FAILED: both failed/);
  assert.equal(seen.length, 1);
  status = "reset";
  seen = [];
  assert.equal((await invoke()).isError, true);
  assert.equal(seen.length, 1, "an ordinary disconnect is never an instruction to replay");
});

function answerCalls(onCall = () => {}) {
  return http.createServer((req, res) => {
    req.resume().on("end", () => {
      res.end(JSON.stringify({ ok: true, output: "ran" }));
      onCall(req);
    });
  });
}

const readCall = { name: "read", arguments: { path: "a.txt" }, call_id: "1" };

test("a tool call never goes out on a connection that the last brain closes", async (t) => {
  const { forwardToolCall } = await import("../harness-tools.mjs");
  // After a hot switch the old brain closes its idle connections. The adapter may send its next call before it knows.
  const brain = answerCalls((req) => req.socket.end());
  await new Promise((resolve) => brain.listen(0, "127.0.0.1", resolve));
  t.after(() => new Promise((resolve) => brain.close(resolve)));
  for (let call = 0; call < 3; call++) {
    const reply = await forwardToolCall(`http://127.0.0.1:${brain.address().port}/mcp/tool`, "token", readCall);
    assert.deepEqual(reply, { content: [{ type: "text", text: "ran" }], isError: false });
  }
});

test("a tool call waits for the next brain while nobody listens on the port", async (t) => {
  const { forwardToolCall } = await import("../harness-tools.mjs");
  let calls = 0;
  const brain = answerCalls(() => calls++);
  await new Promise((resolve) => brain.listen(0, "127.0.0.1", resolve));
  const { port } = brain.address();
  await new Promise((resolve) => brain.close(resolve));
  t.after(() => new Promise((resolve) => brain.close(resolve)));
  const reply = forwardToolCall(`http://127.0.0.1:${port}/mcp/tool`, "token", readCall);
  const opens = setTimeout(() => brain.listen(port, "127.0.0.1"), 300);
  t.after(() => clearTimeout(opens));
  assert.deepEqual(await reply, { content: [{ type: "text", text: "ran" }], isError: false });
  assert.equal(calls, 1);
});

test("a tool call asks a slow keeper again, and a keeper that is gone only once", async (t) => {
  const { default: net } = await import("node:net");
  const { waitForHandoff } = await import("../harness-tools.mjs");
  let asked = 0;
  const keeper = net.createServer((socket) => {
    socket.on("error", () => {});
    // The first question gets no answer, as on a machine that is busy with the switch.
    socket.once("data", () => {
      if (++asked === 2) socket.end(JSON.stringify({ ok: true, status: { status: "switched" } }) + "\n");
    });
  });
  await new Promise((resolve) => keeper.listen(0, "127.0.0.1", resolve));
  t.after(() => keeper.close());
  const handoff = { keeper: { host: "127.0.0.1", port: keeper.address().port }, deploy_id: 7 };
  await waitForHandoff(handoff, undefined, 30_000);
  assert.equal(asked, 2);
  await new Promise((resolve) => keeper.close(resolve));
  await assert.rejects(waitForHandoff(handoff, undefined, 30_000), { code: "ECONNREFUSED" });
});

test("stdin end aborts all pending in-flight requests cleanly and exits 0", { timeout: HANG_MS }, async (t) => {
  let receivedCount = 0;
  let closedCount = 0;
  let resolveBothReceived;
  let resolveBothClosed;
  const bothReceived = new Promise((r) => {
    resolveBothReceived = r;
  });
  const bothClosed = new Promise((r) => {
    resolveBothClosed = r;
  });

  const origin = await serve(t, (req, res) => {
    req.resume();
    receivedCount += 1;
    if (receivedCount === 2) resolveBothReceived();
    res.once("close", () => {
      closedCount += 1;
      if (closedCount === 2) resolveBothClosed();
    });
  });

  const adapter = startAdapter(t, { HARNESS_MCP_ENDPOINT: origin + "/mcp/tool", HARNESS_MCP_TOKEN: "test-token" });
  adapter.send({
    jsonrpc: "2.0",
    id: 1,
    method: "tools/call",
    params: { name: "slow_a", _meta: { progressToken: 1 } },
  });
  adapter.send({ jsonrpc: "2.0", id: 2, method: "tools/call", params: { name: "slow_b" } });

  await bothReceived;
  adapter.child.stdin.end();

  await bothClosed;
  assert.equal(await adapter.exited, 0, adapter.stderr());
  assert.equal(closedCount, 2);
  assert.equal(adapter.stderr(), "");
});

test("stdout EPIPE error is handled gracefully without uncaught crash", { timeout: HANG_MS }, async (t) => {
  const { PassThrough } = await import("node:stream");
  const { runStdioServer } = await import("../harness-tools.mjs");

  let received, closed;
  const started = new Promise((r) => {
    received = r;
  });
  const disconnected = new Promise((r) => {
    closed = r;
  });
  const origin = await serve(t, (req, res) => {
    req.resume();
    received();
    res.once("close", closed);
  });

  // 1. In-process stream EPIPE: aborts pending HTTP request and exits cleanly with 0
  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const exitCodes = [];
  runStdioServer({
    stdin,
    stdout,
    env: {
      HARNESS_MCP_ENDPOINT: origin + "/mcp/tool",
      HARNESS_MCP_TOKEN: "test-token",
    },
    exit: (code) => exitCodes.push(code),
  });
  stdin.write(JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/call", params: { name: "slow" } }) + "\n");
  await started;
  stdout.emit("error", Object.assign(new Error("write EPIPE"), { code: "EPIPE" }));
  await disconnected;
  assert.deepEqual(exitCodes, [0]);

  // 2. Real subprocess writing to a closed stdout pipe exits cleanly without EPIPE crash
  const adapter = startAdapter(t);
  adapter.child.stdout.destroy();
  // Send a burst of pings so stdout write hits the broken pipe
  for (let id = 1; id <= 20; id++) adapter.send({ jsonrpc: "2.0", id, method: "ping" });
  adapter.child.stdin.end();
  assert.equal(await adapter.exited, 0, adapter.stderr());
  assert.equal(adapter.stderr(), "");
});

test("bounded timeouts abort hung tool calls and stuck waitForHandoff loops", { timeout: HANG_MS }, async (t) => {
  const { default: net } = await import("node:net");
  const { forwardToolCall, createMcpHandler, waitForHandoff } = await import("../harness-tools.mjs");

  let reqClosed;
  const closed = new Promise((r) => {
    reqClosed = r;
  });
  const hungServer = http.createServer((req, res) => {
    req.resume();
    res.once("close", reqClosed);
  });
  await new Promise((resolve) => hungServer.listen(0, "127.0.0.1", resolve));
  t.after(() => {
    hungServer.closeAllConnections();
    hungServer.close();
  });

  const handle = createMcpHandler({
    HARNESS_MCP_ENDPOINT: `http://127.0.0.1:${hungServer.address().port}/mcp/tool`,
    HARNESS_MCP_TOKEN: "tok",
    HARNESS_MCP_CALL_TIMEOUT_MS: "60",
  });
  const callRes = await handle({ id: 1, method: "tools/call", params: { name: "hung" } });
  assert.equal(callRes.result.isError, true);
  assert.match(callRes.result.content[0].text, /MCP_TIMEOUT/);
  await closed;

  // Stuck keeper always returning 'queued' must time out with HOT_HANDOFF_TIMEOUT
  const keeper = net.createServer((s) => {
    s.once("data", () => {
      s.end(JSON.stringify({ ok: true, status: { status: "queued" } }) + "\n");
    });
  });
  await new Promise((resolve) => keeper.listen(0, "127.0.0.1", resolve));
  t.after(() => new Promise((resolve) => keeper.close(resolve)));

  const fakeAddress = "mock-keeper-timeout-test";
  const origConnect = net.createConnection;
  t.mock.method(net, "createConnection", function (endpoint, ...rest) {
    return endpoint === fakeAddress
      ? origConnect.call(this, keeper.address().port, "127.0.0.1")
      : origConnect.call(this, endpoint, ...rest);
  });

  await assert.rejects(
    () => waitForHandoff({ keeper: fakeAddress, deploy_id: 99 }, undefined, 80),
    /HOT_HANDOFF_TIMEOUT/,
  );

  // Also verify forwardToolCall honors handoffTimeoutMs
  const handoffServer = http.createServer((req, res) => {
    req.resume();
    res.end(JSON.stringify({ handoff: { resend: "reattach", keeper: fakeAddress, deploy_id: 99 } }));
  });
  await new Promise((resolve) => handoffServer.listen(0, "127.0.0.1", resolve));
  t.after(() => {
    handoffServer.closeAllConnections();
    handoffServer.close();
  });

  const fwd = await forwardToolCall(
    `http://127.0.0.1:${handoffServer.address().port}/mcp/tool`,
    "tok",
    { name: "edit", arguments: {}, call_id: "1" },
    undefined,
    undefined,
    undefined,
    { handoffTimeoutMs: 80 },
  );
  assert.equal(fwd.isError, true);
  assert.match(fwd.content[0].text, /HOT_HANDOFF_TIMEOUT/);
});

test("a tool call outlasts the longest server wait and reports progress only while it is open", {
  timeout: HANG_MS,
}, async (t) => {
  const { createMcpHandler } = await import("../harness-tools.mjs");
  const open = [];
  let allReceived;
  const received = new Promise((r) => {
    allReceived = r;
  });
  const origin = await serve(t, (req, res) => {
    req.resume();
    open.push(res);
    if (open.length === 3) allReceived();
  });

  t.mock.timers.enable({ apis: ["setTimeout", "setInterval"] });
  const beats = [];
  const handle = createMcpHandler(
    {
      HARNESS_MCP_ENDPOINT: origin + "/mcp/tool",
      HARNESS_MCP_TOKEN: "tok",
    },
    (msg) => beats.push(msg),
  );
  const call = (id, _meta) =>
    handle({ id, method: "tools/call", params: { name: "subagent", ...(_meta && { _meta }) } });
  const waiting = call(1, { progressToken: 7 });
  const silent = call(2);
  const cancelled = call(3, { progressToken: 9 });
  await received;
  await handle({ method: "notifications/cancelled", params: { requestId: 3 } });
  assert.equal(await cancelled, null);

  // The server allows a 3600 s child wait and sets no limit at all on a synchronous child.
  t.mock.timers.tick(3 * 3_600_000);
  assert.ok(beats.length > 0);
  assert.ok(
    beats.every(
      (m) =>
        m.jsonrpc === "2.0" &&
        m.id === undefined &&
        m.method === "notifications/progress" &&
        m.params.progressToken === 7,
    ),
    "only the open call that asked for progress gets it",
  );
  assert.ok(
    beats.every((m, i) => i === 0 || m.params.progress > beats[i - 1].params.progress),
    "progress must increase",
  );

  for (const res of open) res.end(JSON.stringify({ ok: true, output: "child done" }));
  for (const reply of await Promise.all([waiting, silent])) {
    assert.deepEqual(reply.result, { content: [{ type: "text", text: "child done" }], isError: false });
  }
  const sent = beats.length;
  t.mock.timers.tick(3_600_000);
  assert.equal(beats.length, sent, "nothing is reported after the reply");
});
