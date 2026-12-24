import { createHash, randomBytes, timingSafeEqual } from "node:crypto";
import { createReadStream, readFileSync } from "node:fs";
import { createServer } from "node:http";
import { join } from "node:path";
import { createInterface } from "node:readline";

const sha = (value) => createHash("sha256").update(JSON.stringify(value)).digest("hex");
const mismatch = () =>
  Object.assign(new Error("Claude cache baseline cannot be verified"), { code: "KEEPALIVE_PREFIX_CHANGED" });

// SDK request shapes are already in the native transcript. Never copy prompts,
// tools, project settings or credentials to the Harness keepalive record.
export async function nativeCachePrefix(file, sessionId, model) {
  const shapes = new Map();
  const history = createHash("sha256");
  let shapeHash;
  try {
    const input = createReadStream(file, { encoding: "utf8" });
    try {
      for await (const line of createInterface({ input, crlfDelay: Infinity })) {
        if (!line) continue;
        const row = JSON.parse(line);
        if (row.sessionId !== sessionId) continue;
        if (row.uuid) history.update(line).update("\n");
        if (row.type === "api-request-shape") shapes.set(row.shapeHash, row.shape);
        if (row.type === "api-request" && row.params?.model === model) shapeHash = row.shapeHash;
      }
    } finally {
      input.destroy();
    }
  } catch {
    throw mismatch();
  }
  const shape = shapes.get(shapeHash);
  if (!Array.isArray(shape?.system) || !Array.isArray(shape?.tools)) throw mismatch();
  return { shape, fingerprint: sha([shape, history.digest("hex")]) };
}

export function cacheOptionFingerprint(options, channel, selfcheck) {
  const env = Object.entries(options.env)
    .filter(
      ([k, v]) =>
        v !== undefined &&
        /^(ANTHROPIC_|CLAUDE_|FORCE_PROMPT_CACHING_5M$|DISABLE_)/i.test(k) &&
        !/^(CLAUDE_CODE_(SESSION_ID|MAX_OUTPUT_TOKENS)|CLAUDE_AGENT_SDK_VERSION)$/i.test(k),
    )
    .sort(([a], [b]) => a.localeCompare(b));
  const project = ["settings.json", "settings.local.json"].map((name) => {
    try {
      return sha(readFileSync(join(options.cwd, ".claude", name), "utf8"));
    } catch (e) {
      if (e.code === "ENOENT") return null;
      throw mismatch();
    }
  });
  const {
    cwd,
    model,
    effort,
    maxThinkingTokens,
    tools,
    skills,
    settingSources,
    permissionMode,
    allowedTools,
    extraArgs,
    strictMcpConfig,
    pathToClaudeCodeExecutable,
  } = options;
  return sha([
    channel,
    selfcheck?.sdk?.version,
    selfcheck?.cli?.version,
    cwd,
    model,
    effort,
    maxThinkingTokens,
    tools,
    skills,
    settingSources,
    permissionMode,
    allowedTools,
    extraArgs,
    strictMcpConfig,
    pathToClaudeCodeExecutable,
    env,
    project,
  ]);
}

export const systemDigest = (prompt) => sha(prompt ?? null);

export function mcpScriptDigest(script) {
  try {
    return sha(readFileSync(script, "utf8"));
  } catch {
    throw mismatch();
  }
}

export function recoverSystem(shape, digest) {
  if (systemDigest(null) === digest) return undefined;
  const block = shape.system.find((b) => b.type === "text" && systemDigest(b.text) === digest);
  if (!block) throw mismatch();
  return block.text;
}

export function recoverCatalog(shape, servers) {
  const tools = [];
  for (const tool of shape.tools) {
    const server = servers.find(({ name }) => tool.name?.startsWith("mcp__" + name + "__"));
    if (
      !server ||
      !tool.input_schema ||
      typeof tool.description !== "string" ||
      Object.entries(tool).some(
        ([k, v]) =>
          !["name", "description", "input_schema"].includes(k) &&
          // The CLI adds this transport flag itself and re-adds it on the restored fork.
          !(k === "eager_input_streaming" && v === true),
      )
    )
      throw mismatch();
    // The Harness shim filters by namespace. Builtins have unqualified names.
    tools.push({
      name: server.name === "harness" ? tool.name.slice(14) : tool.name,
      description: tool.description,
      inputSchema: tool.input_schema,
    });
  }
  return tools;
}

// Restored forks can discover only this verified historical tool surface.
// They never get a real turn's endpoint or permission to execute a tool.
export async function openCacheCatalog(tools, servers, script) {
  if (!servers.length) return { mcpServers: {}, close() {} };
  const token = randomBytes(32).toString("hex");
  const directory = JSON.stringify({ tools });
  const server = createServer((req, res) => {
    const key = Buffer.from(req.headers["x-harness-mcp-token"] ?? "");
    if (
      req.method !== "GET" ||
      req.url !== "/mcp/tool" ||
      req.headers["x-harness-mcp-catalog"] !== "keepalive" ||
      key.length !== token.length ||
      !timingSafeEqual(key, Buffer.from(token))
    )
      return res.writeHead(403).end();
    res.writeHead(200, { "content-type": "application/json" }).end(directory);
  });
  const close = () => {
    server.closeAllConnections();
    server.close();
  };
  try {
    await new Promise((resolve, reject) => {
      server.once("error", reject);
      server.listen(0, "127.0.0.1", resolve);
    });
    const endpoint = "http://127.0.0.1:" + server.address().port + "/mcp/tool";
    return {
      close,
      mcpServers: Object.fromEntries(
        servers.map(({ name, always_load }) => [
          name,
          {
            command: process.execPath,
            args: [script],
            alwaysLoad: always_load,
            env: {
              HARNESS_MCP_ENDPOINT: endpoint,
              HARNESS_MCP_TOKEN: token,
              HARNESS_MCP_CATALOG: "keepalive",
              HARNESS_MCP_BUILTINS_ONLY: "true",
              ...(name !== "harness" && { HARNESS_MCP_SERVER: name }),
            },
          },
        ]),
      ),
    };
  } catch (err) {
    close();
    throw err;
  }
}
