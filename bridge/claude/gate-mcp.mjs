// 最小 stdio MCP 服务器：wait_gate 工具挂起 N 秒，模拟 Gate 等待。
// Minimal stdio MCP server: wait_gate blocks for N seconds to emulate a pending Gate.
let buf = "";
const send = (m) => process.stdout.write(JSON.stringify(m) + "\n");
process.stdin.on("data", (d) => {
  buf += d;
  let i;
  while ((i = buf.indexOf("\n")) >= 0) {
    const line = buf.slice(0, i).trim();
    buf = buf.slice(i + 1);
    if (!line) continue;
    const m = JSON.parse(line);
    if (m.method === "initialize")
      send({
        jsonrpc: "2.0",
        id: m.id,
        result: {
          protocolVersion: m.params.protocolVersion,
          capabilities: { tools: {} },
          serverInfo: { name: "gate", version: "0.0.1" },
        },
      });
    else if (m.method === "tools/list")
      send({
        jsonrpc: "2.0",
        id: m.id,
        result: {
          tools: [
            {
              name: "wait_gate",
              description: "Blocks for the given seconds then returns GATE_OPENED.",
              inputSchema: { type: "object", properties: { seconds: { type: "number" } }, required: ["seconds"] },
            },
          ],
        },
      });
    else if (m.method === "tools/call") {
      const s = Number(m.params.arguments?.seconds ?? 5);
      setTimeout(
        () =>
          send({ jsonrpc: "2.0", id: m.id, result: { content: [{ type: "text", text: `GATE_OPENED after ${s}s` }] } }),
        s * 1000,
      );
    } else if (m.id !== undefined) send({ jsonrpc: "2.0", id: m.id, result: {} });
  }
});
