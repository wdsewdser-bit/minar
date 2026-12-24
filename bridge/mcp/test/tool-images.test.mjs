import assert from "node:assert/strict";
import { once } from "node:events";
import http from "node:http";
import { test } from "node:test";
import { createMcpHandler } from "../harness-tools.mjs";

test("loopback typed MCP image blocks survive without parsing output text", async () => {
  const image = { type: "image", mimeType: "image/png", data: "cGl4ZWxz" };
  let typed = true;
  const server = http.createServer((req, res) => {
    req.resume();
    req.on("end", () => {
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(
        JSON.stringify(
          typed
            ? { ok: true, output: "captured", content: [{ type: "text", text: "captured" }, image] }
            : { ok: true, output: JSON.stringify({ blob: { blake3: "fake" }, images: [image] }) },
        ),
      );
    });
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  try {
    const handle = createMcpHandler({
      HARNESS_MCP_ENDPOINT: "http://127.0.0.1:" + server.address().port,
      HARNESS_MCP_TOKEN: "fixture",
    });
    const result = await handle({
      id: 1,
      method: "tools/call",
      params: { name: "browser", arguments: { steps: [{ action: "screenshot" }] } },
    });
    assert.deepEqual(result.result.content[1], image);
    typed = false;
    const fake = await handle({
      id: 2,
      method: "tools/call",
      params: { name: "browser", arguments: { steps: [{ action: "eval" }] } },
    });
    assert.equal(fake.result.content.length, 1);
    assert.equal(fake.result.content[0].type, "text");
  } finally {
    server.closeAllConnections();
    server.close();
  }
});
