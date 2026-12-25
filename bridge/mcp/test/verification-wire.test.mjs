import assert from "node:assert/strict";
import { once } from "node:events";
import { readFile } from "node:fs/promises";
import http from "node:http";
import test from "node:test";
import { HANG_MS } from "../../test/child.mjs";
import { createMcpHandler } from "../harness-tools.mjs";

const cases = JSON.parse(await readFile(new URL("../fixtures/verification-wire.json", import.meta.url), "utf8"));

test("offline verification wire preserves tool-call identity and inner verdict at the MCP adapter", {
  timeout: HANG_MS,
}, async (t) => {
  const seen = [];
  const server = http.createServer(async (req, res) => {
    let raw = "";
    req.setEncoding("utf8");
    for await (const chunk of req) raw += chunk;
    const sdkId = req.headers["x-harness-sdk-tool-use-id"];
    seen.push({ method: req.method, url: req.url, headers: req.headers, payload: JSON.parse(raw) });
    const fixture = cases.find((sample) => sample.id === sdkId);
    if (!fixture) return res.writeHead(404).end("{}");
    const receipt = JSON.stringify(fixture.result);
    const envelope = {
      ok: !fixture.is_error,
      is_error: fixture.is_error,
      output: receipt,
    };
    // Exercise both real adapter paths: prefer explicit MCP content (which may
    // contain bridge-only material) but still support the older text fallback.
    if (!fixture.is_error) {
      envelope.output = "unused fallback text";
      envelope.content = [{ type: "text", text: receipt }];
    }
    res.writeHead(200, { "Content-Type": "application/json" });
    res.end(JSON.stringify(envelope));
  });
  const listening = once(server, "listening");
  server.listen(0, "127.0.0.1");
  t.after(
    () =>
      new Promise((resolve, reject) => {
        server.close((err) => (err ? reject(err) : resolve()));
        server.closeAllConnections();
      }),
  );
  await listening;

  const handle = createMcpHandler({
    HARNESS_MCP_ENDPOINT: `http://127.0.0.1:${server.address().port}/mcp/tool`,
    HARNESS_MCP_TOKEN: "offline-test",
    HARNESS_MCP_CATALOG: "offline-catalog",
  });
  const results = await Promise.all(
    cases.map(async (fixture, i) => {
      const id = i + 1;
      const received = await handle({
        jsonrpc: "2.0",
        id,
        method: "tools/call",
        params: { name: "run_code", arguments: fixture.input, _meta: { "claudecode/toolUseId": fixture.id } },
      });
      assert.deepEqual(received, {
        jsonrpc: "2.0",
        id,
        result: {
          isError: fixture.is_error,
          content: [{ type: "text", text: JSON.stringify(fixture.result) }],
        },
      });
      return JSON.parse(received.result.content[0].text);
    }),
  );
  assert.equal(results[0].value.status, "passed");
  assert.equal(results[1].value.status, "incomplete");
  assert.equal(results[2].value.valid, false);
  assert.equal(results[3].error.code, "PERMISSION_DENIED");

  assert.equal(seen.length, cases.length);
  assert.equal(new Set(seen.map((call) => call.headers["x-harness-mcp-call-key"]).filter(Boolean)).size, cases.length);
  for (const [i, fixture] of cases.entries()) {
    const call = seen.find((call) => call.headers["x-harness-sdk-tool-use-id"] === fixture.id);
    assert.ok(call, fixture.id);
    assert.equal(call.method, "POST");
    assert.equal(call.url, "/mcp/tool");
    assert.equal(call.headers["x-harness-mcp-catalog"], "offline-catalog");
    assert.equal(call.headers["x-harness-mcp-token"], "offline-test");
    assert.deepEqual(call.payload, { name: "run_code", arguments: fixture.input, call_id: String(i + 1) });
  }
});
