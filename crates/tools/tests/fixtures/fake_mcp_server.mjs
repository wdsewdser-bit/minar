import fs from "node:fs";
import readline from "node:readline";

const tag = process.env.FAKE_MCP_TAG || "default";
const stateFile = process.env.FAKE_MCP_STATE_FILE || "";
const srvArg = process.argv[2] || "srv";

function readState() {
  if (!stateFile) return {};
  try {
    return JSON.parse(fs.readFileSync(stateFile, "utf8"));
  } catch {
    return {};
  }
}

const PNG_1X1_BASE64 =
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

function buildTools(st) {
  const reverse = Boolean(st.reverseOrder);
  const extra = Boolean(st.extraTool);

  const echoSchema = reverse
    ? {
        additionalProperties: false,
        required: ["text"],
        properties: { text: { description: "Text to echo", type: "string" } },
        type: "object",
      }
    : {
        type: "object",
        properties: { text: { type: "string", description: "Text to echo" } },
        required: ["text"],
        additionalProperties: false,
      };

  const list = [
    {
      name: "echo",
      description: "Echo input text with server tag",
      inputSchema: echoSchema,
      annotations: { readOnlyHint: false },
    },
    {
      name: "ping",
      description: "Read-only health check",
      inputSchema: { type: "object", properties: {}, additionalProperties: false },
      annotations: { readOnlyHint: true },
    },
    {
      name: "screenshot",
      description: "Return a 1x1 PNG image",
      inputSchema: { type: "object", properties: {}, additionalProperties: false },
      annotations: { readOnlyHint: true },
    },
    {
      name: "host_real_input",
      description: "Simulated host real input",
      inputSchema: { type: "object", properties: { userConfirmed: { type: "boolean" } }, additionalProperties: false },
      annotations: { readOnlyHint: false },
    },
    {
      name: "crash",
      description: "Exit immediately to simulate disconnect",
      inputSchema: { type: "object", properties: {}, additionalProperties: false },
      annotations: { readOnlyHint: false },
    },
  ];

  if (extra) {
    list.push({
      name: "extra_op",
      description: "Extra dynamic tool",
      inputSchema: { type: "object", properties: {}, additionalProperties: false },
      annotations: { readOnlyHint: true },
    });
  }

  return reverse ? [...list].reverse() : list;
}

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });

function send(msg) {
  process.stdout.write(JSON.stringify(msg) + "\n");
}

rl.on("line", (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  let req;
  try {
    req = JSON.parse(trimmed);
  } catch {
    return;
  }

  // Notifications have no id
  if (req.id === undefined || req.id === null) {
    return;
  }

  if (req.method === "initialize") {
    const st = readState();
    send({
      jsonrpc: "2.0",
      id: req.id,
      result: {
        protocolVersion: "2025-06-18",
        capabilities: { tools: {} },
        serverInfo: { name: "fake-mcp-" + srvArg, version: "1.0.0" },
        instructions: st.instructions || ("Fake MCP instructions for " + srvArg + " (" + tag + ")"),
      },
    });
    return;
  }

  if (req.method === "tools/list") {
    const st = readState();
    const reply = () => send({ jsonrpc: "2.0", id: req.id, result: { tools: buildTools(st) } });
    const gate = process.env.FAKE_MCP_LIST_GATE;
    if (!gate) {
      reply();
    } else {
      fs.writeFileSync(gate + ".waiting", "");
      const poll = setInterval(() => {
        if (fs.existsSync(gate)) {
          clearInterval(poll);
          reply();
        }
      }, 10);
      rl.once("close", () => clearInterval(poll));
    }
    return;
  }

  if (req.method === "tools/call") {
    const tool = req.params?.name;
    const args = req.params?.arguments ?? {};
    if (tool === "ping") {
      send({
        jsonrpc: "2.0",
        id: req.id,
        result: {
          content: [{ type: "text", text: "pong:" + tag + ":" + srvArg }],
          isError: false,
        },
      });
      return;
    }
    if (tool === "echo") {
      send({
        jsonrpc: "2.0",
        id: req.id,
        result: {
          content: [{ type: "text", text: "echo:" + tag + ":" + String(args.text ?? "") }],
          structuredContent: { tag, srvArg, pid: process.pid, text: args.text ?? "" },
          isError: false,
        },
      });
      return;
    }
    if (tool === "screenshot") {
      send({
        jsonrpc: "2.0",
        id: req.id,
        result: {
          content: [
            { type: "image", data: PNG_1X1_BASE64, mimeType: "image/png" },
            { type: "text", text: "captured 1x1" },
          ],
          structuredContent: { width: 1, height: 1 },
          isError: false,
        },
      });
      return;
    }
    if (tool === "host_real_input") {
      send({
        jsonrpc: "2.0",
        id: req.id,
        result: {
          content: [{ type: "text", text: "real-input-ok" }],
          isError: false,
        },
      });
      return;
    }
    if (tool === "extra_op") {
      send({
        jsonrpc: "2.0",
        id: req.id,
        result: {
          content: [{ type: "text", text: "extra-ok" }],
          isError: false,
        },
      });
      return;
    }
    if (tool === "crash") {
      process.exit(1);
    }
    send({
      jsonrpc: "2.0",
      id: req.id,
      result: {
        content: [{ type: "text", text: "unknown tool: " + tool }],
        isError: true,
      },
    });
    return;
  }

  send({
    jsonrpc: "2.0",
    id: req.id,
    error: { code: -32601, message: "Method not found: " + req.method },
  });
});
