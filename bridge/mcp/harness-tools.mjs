// Shared zero-dependency stdio MCP server for Harness (W14 / W13b).
// Exposes classic tools and, when pinned by Rust, the session's external MCP catalog.
// Both catalog reads and tool calls use the same authenticated Harness loopback endpoint.
import { BROWSER_TOOL } from './browser-tool.mjs';
import http from 'node:http';
import https from 'node:https';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

export const HARNESS_TOOLS = [
  BROWSER_TOOL,
  {
    name: 'read',
    description: 'Read file lines or symbol outline within workspace with BLAKE3 short revision.',
    inputSchema: {
      type: 'object',
      properties: {
        path: { type: 'string', description: 'Relative path inside workspace.' },
        start: { type: 'integer', minimum: 1, description: '1-based start line.' },
        end: { type: 'integer', minimum: 1, description: '1-based inclusive end line.' },
        outline_only: { type: 'boolean', description: 'Return symbol outline only.' },
        rationale: { type: 'string', description: 'Optional brief reason when rationale mode is enabled.' },
      },
      required: ['path'],
      additionalProperties: false,
    },
  },
  {
    name: 'write',
    description: 'Write file contents within workspace (optional expected_rev CAS guard).',
    inputSchema: {
      type: 'object',
      properties: {
        path: { type: 'string', description: 'Relative path inside workspace.' },
        content: { type: 'string', description: 'Full file content to write.' },
        expected_rev: { type: 'string', description: 'Optional 8-char BLAKE3 revision guard.' },
        force: { type: 'boolean', description: 'Force overwrite if creating/replacing.' },
        rationale: { type: 'string', description: 'Optional brief reason when rationale mode is enabled.' },
      },
      required: ['path', 'content'],
      additionalProperties: false,
    },
  },
  {
    name: 'edit',
    description: 'Apply line-anchored edits guarded by expected_rev (BLAKE3[0..8]).',
    inputSchema: {
      type: 'object',
      properties: {
        path: { type: 'string', description: 'Relative path inside workspace.' },
        edits: {
          type: 'array',
          items: {
            type: 'object',
            properties: {
              start: { type: 'integer', minimum: 1 },
              end: { type: 'integer', minimum: 1 },
              old_anchor: { type: 'string' },
              new_text: { type: 'string' },
            },
            required: ['start', 'end', 'old_anchor', 'new_text'],
            additionalProperties: false,
          },
        },
        expected_rev: { type: 'string', description: 'Required 8-char BLAKE3 revision from read.' },
        rationale: { type: 'string', description: 'Optional brief reason when rationale mode is enabled.' },
      },
      required: ['path', 'edits', 'expected_rev'],
      additionalProperties: false,
    },
  },
  {
    name: 'glob',
    description: 'Find workspace files matching a glob pattern.',
    inputSchema: {
      type: 'object',
      properties: {
        pattern: { type: 'string', description: 'Glob pattern.' },
        path: { type: 'string', description: 'Optional relative subdirectory.' },
        max_files: { type: 'integer', minimum: 1, description: 'Optional max files limit.' },
        rationale: { type: 'string', description: 'Optional brief reason when rationale mode is enabled.' },
      },
      required: ['pattern'],
      additionalProperties: false,
    },
  },
  {
    name: 'grep',
    description: 'Search workspace files with regex pattern and optional glob filter.',
    inputSchema: {
      type: 'object',
      properties: {
        pattern: { type: 'string', description: 'Regex pattern.' },
        path: { type: 'string', description: 'Optional relative path or file.' },
        glob: { type: 'string', description: 'Optional glob filter.' },
        context_lines: { type: 'integer', minimum: 0 },
        max_matches: { type: 'integer', minimum: 1 },
        rationale: { type: 'string', description: 'Optional brief reason when rationale mode is enabled.' },
      },
      required: ['pattern'],
      additionalProperties: false,
    },
  },
  {
    name: 'bash',
    description: 'Execute a shell command inside workspace.',
    inputSchema: {
      type: 'object',
      properties: {
        cmd: { type: 'string', description: 'Command string to execute.' },
        cwd: { type: 'string', description: 'Optional relative working directory.' },
        timeout_ms: { type: 'integer', minimum: 100 },
        shell: { type: 'string', enum: ['powershell', 'pwsh', 'cmd', 'sh'] },
        rationale: { type: 'string', description: 'Optional brief reason when rationale mode is enabled.' },
      },
      required: ['cmd'],
      additionalProperties: false,
    },
  },
];

HARNESS_TOOLS.push({
  name: 'subagent',
  description: 'Run a stateless self-contained TaskBrief with the selected tier (default med). Parent permissions apply; returns findings without changing the main model.',
  inputSchema: {
    type: 'object',
    properties: {
      brief: { type: 'string' },
      preset: { type: 'string' },
      tier: { type: 'string', enum: ['low', 'med', 'high', 'xhigh'] },
      model: { type: 'string' },
      thinking: { type: 'string', enum: ['off', 'low', 'medium', 'high', 'xhigh'] },
      files: { type: 'array', items: { type: 'string' } },
      timeout_ms: { type: 'integer', minimum: 100, maximum: 120000 },
      allow_write: { type: 'boolean' },
      rationale: { type: 'string', description: 'Purpose of this operation.' },
    },
    required: ['brief'],
    additionalProperties: false,
  },
});

const SESSION_LOGS_TOOL = {
  name: 'session_logs',
  description: 'Read recent tool outputs, errors, and runtime logs from the current session (readonly).',
  inputSchema: {
    type: 'object',
    properties: {
      limit: { type: 'integer', minimum: 1, maximum: 50, description: 'Max recent entries (default 20).' },
      only_errors: { type: 'boolean', description: 'Return only failed tool outputs and recorded errors.' },
      keyword: { type: 'string', description: 'Optional case-insensitive substring filter.' },
      rationale: { type: 'string', description: 'Optional brief reason when rationale mode is enabled.' },
    },
    additionalProperties: false,
  },
};

const READONLY_TOOLS = new Set(['read', 'grep', 'glob']);

export function harnessToolsForEnv(env) {
  let tools = structuredClone(HARNESS_TOOLS);
  if (env.HARNESS_BROWSER_ENABLED === 'false') tools = tools.filter(t => t.name !== 'browser');
  if (env.HARNESS_READONLY === 'true') {
    tools = tools.filter((t) => READONLY_TOOLS.has(t.name));
    if (env.HARNESS_SESSION_LOGS === 'true') {
      tools.push(structuredClone(SESSION_LOGS_TOOL));
    }
  } else if (env.HARNESS_DISABLE_SUBAGENT === 'true') {
    tools = tools.filter((t) => t.name !== 'subagent');
  }
  for (const tool of tools) {
    const rationale = tool.inputSchema.properties.rationale;
    rationale.description = env.HARNESS_RATIONALE_STYLE === 'legacy' ? 'Operation note: why execute this step, alternatives already ruled out, and expected result. At least 15 non-whitespace characters when enabled. Repair only once if rejected before execution; never replay an executed command.' : 'Purpose of this operation.';
    if (env.HARNESS_RATIONALE_REQUIRED === 'true') {
      rationale.minLength = 15;
      tool.inputSchema.required ??= [];
      tool.inputSchema.required.push('rationale');
    }
  }
  return tools;
}

export function hasHarnessEnv(env = process.env) {
  const endpoint = String(env.HARNESS_MCP_ENDPOINT ?? '').trim();
  const token = String(env.HARNESS_MCP_TOKEN ?? '').trim();
  return endpoint.length > 0 && token.length > 0;
}

function requestHarness(endpoint, token, { payload, catalog }) {
  return new Promise((resolve, reject) => {
    let parsedUrl;
    try {
      parsedUrl = new URL(endpoint);
    } catch (err) {
      reject(new Error(`MCP_INVALID_ENDPOINT: ${err?.message ?? err}`));
      return;
    }

    const body = catalog ? undefined : JSON.stringify(payload);
    const mod = parsedUrl.protocol === 'https:' ? https : http;
    const req = mod.request(
      parsedUrl,
      {
        method: catalog ? 'GET' : 'POST',
        headers: {
          'X-Harness-Mcp-Token': token,
          ...(catalog ? { 'X-Harness-Mcp-Catalog': catalog } : {
            'Content-Type': 'application/json',
            'Content-Length': Buffer.byteLength(body),
          }),
        },
      },
      (res) => {
        const chunks = [];
        res.on('data', (chunk) => chunks.push(chunk));
        res.on('end', () => {
          const raw = Buffer.concat(chunks).toString('utf8');
          let data = null;
          try {
            data = raw ? JSON.parse(raw) : null;
          } catch {
            data = null;
          }
          if (res.statusCode >= 200 && res.statusCode < 300 && data && typeof data === 'object') {
            resolve(data);
            return;
          }
          const detail = data?.output ?? (raw || res.statusMessage || 'unknown error');
          reject(new Error(`MCP_HTTP_${res.statusCode}: ${detail}`));
        });
      },
    );

    // A catalog has no approvals to wait for; tool calls may wait indefinitely.
    req.setTimeout(catalog ? 3_000 : 0, () => req.destroy(new Error('MCP catalog request timed out')));
    req.on('error', (err) => reject(new Error(`MCP_TRANSPORT_ERROR: ${err.message}`)));
    req.end(body);
  });
}

export async function forwardToolCall(endpoint, token, payload) {
  try {
    const data = await requestHarness(endpoint, token, { payload });
    const text = typeof data.output === 'string' ? data.output : JSON.stringify(data);
    return {
      content: Array.isArray(data.content) ? data.content : [{ type: 'text', text }],
      isError: typeof data.is_error === 'boolean' ? data.is_error : !data.ok,
    };
  } catch (err) {
    return { content: [{ type: 'text', text: err.message }], isError: true };
  }
}

export function createMcpHandler(env = process.env) {
  const server = env.HARNESS_MCP_SERVER;
  const prefix = server ? `mcp__${server}__` : '';
  return async function handleMessage(msg) {
    if (!msg || typeof msg !== 'object') return null;
    const { id, method, params } = msg;
    if (id === undefined || id === null) return null;

    if (method === 'initialize') {
      return {
        jsonrpc: '2.0',
        id,
        result: {
          protocolVersion: typeof params?.protocolVersion === 'string' ? params.protocolVersion : '2024-11-05',
          capabilities: { tools: {} },
          serverInfo: { name: 'harness-tools', version: '0.1.0' },
        },
      };
    }

    if (method === 'ping') {
      return { jsonrpc: '2.0', id, result: {} };
    }

    if (method === 'tools/list') {
      const available = hasHarnessEnv(env);
      const tools = available && !server ? harnessToolsForEnv(env) : [];
      const catalog = env.HARNESS_MCP_CATALOG;
      if (available && catalog && env.HARNESS_READONLY !== 'true') {
        const data = await requestHarness(env.HARNESS_MCP_ENDPOINT.trim(), env.HARNESS_MCP_TOKEN.trim(), { catalog });
        if (!Array.isArray(data.tools)) throw new Error('MCP_INVALID_CATALOG: expected tools array');
        tools.push(...(server
          ? data.tools.filter(tool => tool.name.startsWith(prefix)).map(tool => ({ ...tool, name: tool.name.slice(prefix.length) }))
          : data.tools));
      }
      return { jsonrpc: '2.0', id, result: { tools } };
    }

    if (method === 'tools/call') {
      if (!hasHarnessEnv(env) || (server && (!env.HARNESS_MCP_CATALOG || env.HARNESS_READONLY === 'true'))) {
        return {
          jsonrpc: '2.0',
          id,
          result: {
            content: [
              {
                type: 'text',
                text: 'HARNESS_MCP_UNAVAILABLE: HARNESS_MCP_ENDPOINT and HARNESS_MCP_TOKEN are required',
              },
            ],
            isError: true,
          },
        };
      }
      const endpoint = String(env.HARNESS_MCP_ENDPOINT).trim();
      const token = String(env.HARNESS_MCP_TOKEN).trim();
      const name = String(params?.name ?? '');
      const args = params?.arguments && typeof params.arguments === 'object' ? params.arguments : {};
      const result = await forwardToolCall(endpoint, token, {
        name: prefix + name,
        arguments: args,
        call_id: String(id),
      });
      return { jsonrpc: '2.0', id, result };
    }

    return {
      jsonrpc: '2.0',
      id,
      error: { code: -32601, message: `method not found: ${method}` },
    };
  };
}

function runStdioServer() {
  const handle = createMcpHandler(process.env);
  const send = (obj) => {
    if (obj) process.stdout.write(JSON.stringify(obj) + '\n');
  };

  let buf = '';
  let pending = 0;
  let ended = false;
  const maybeExit = () => {
    if (ended && pending === 0) process.exit(0);
  };

  process.stdin.setEncoding('utf8');
  process.stdin.on('data', (chunk) => {
    buf += chunk;
    let idx;
    while ((idx = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, idx).trim();
      buf = buf.slice(idx + 1);
      if (!line) continue;
      let msg;
      try {
        msg = JSON.parse(line);
      } catch {
        send({ jsonrpc: '2.0', id: null, error: { code: -32700, message: 'parse error' } });
        continue;
      }
      pending += 1;
      handle(msg)
        .then((resp) => send(resp))
        .catch((err) => {
          if (msg && msg.id !== undefined && msg.id !== null) {
            send({ jsonrpc: '2.0', id: msg.id, error: { code: -32603, message: String(err?.message ?? err) } });
          }
        })
        .finally(() => {
          pending -= 1;
          maybeExit();
        });
    }
  });

  process.stdin.on('end', () => {
    ended = true;
    maybeExit();
  });
}

const isMain =
  typeof process.argv[1] === 'string' &&
  path.resolve(process.argv[1]).toLowerCase() === path.resolve(fileURLToPath(import.meta.url)).toLowerCase();

if (isMain) {
  runStdioServer();
}
