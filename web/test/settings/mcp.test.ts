import assert from "node:assert/strict";
import { test } from "node:test";
import {
  formatMcpStatusText,
  isMcpDraftDirty,
  parseArgsText,
  parseCommaList,
  parseEnvJson,
  readNewServer,
  validateAndBuildMcpConfig,
  validateMcpServerName,
} from "../../src/features/settings/cards/mcp.ts";
import type { McpConfig, McpServerConfig } from "../../src/rpc/wire.ts";

const FILES: McpServerConfig = {
  enabled: true,
  command: "node",
  args: ["files.mjs"],
  env: {},
  timeout_secs: 120,
  allowed_tools: [],
  blocked_tools: [],
};

test("the form for a new server is read, or says what is wrong with it", () => {
  const config: McpConfig = { servers: { files: FILES } };
  const form = { name: " tools ", command: " node ", args: '["server.mjs"]', env: '{"A":"1"}', allow: "one, two" };
  assert.deepEqual(readNewServer(form, config), {
    name: "tools",
    server: {
      enabled: true,
      command: "node",
      args: ["server.mjs"],
      env: { A: "1" },
      timeout_secs: 120,
      allowed_tools: ["one", "two"],
      blocked_tools: [],
    },
  });
  const refused = (patch: object, reason: RegExp) =>
    assert.throws(() => readNewServer({ ...form, ...patch }, config), reason);
  refused({ name: "" }, /The server needs a name/);
  refused({ name: "bad__name" }, /The name of the server must not contain '__'/);
  refused({ name: "files" }, /There is already an MCP server 'files'/);
  refused({ command: " " }, /The start command is missing/);
  refused({ env: '{"A":1}' }, /The value of the environment variable A must be a string/);
});

test("server names, lists and the status text are read and written as people type and read them", () => {
  assert.equal(validateMcpServerName("files"), null);
  assert.ok(validateMcpServerName("bad__name"));
  assert.ok(validateMcpServerName(""));

  assert.deepEqual(parseArgsText('["mcp", "--dev"]'), ["mcp", "--dev"]);
  assert.deepEqual(parseCommaList("read_file, list_files\nsearch"), ["read_file", "list_files", "search"]);
  assert.deepEqual(parseEnvJson('{"FOO":"bar"}'), { FOO: "bar" });

  assert.match(
    formatMcpStatusText({ name: "files", enabled: true, state: "connected", tool_count: 15, tools: [], pid: 42 }),
    /Connected · 15 tools · PID 42/,
  );
  assert.equal(
    formatMcpStatusText({ name: "files", enabled: false, state: "disabled", tool_count: 0, tools: [] }),
    "Not in use",
  );
});

test("wrong arguments or variables are refused, and an edit is noticed", () => {
  const saved: McpConfig = { servers: { files: { ...FILES } } };
  const draft = structuredClone(saved);

  const invalidEnv = validateAndBuildMcpConfig(draft, { files: { env: "{bad json" } });
  assert.equal(invalidEnv.ok, false);
  if (!invalidEnv.ok) assert.match(invalidEnv.error, /The environment variables of .* are not valid: /);

  const invalidArgs = validateAndBuildMcpConfig(draft, { files: { args: '["unclosed' } });
  assert.equal(invalidArgs.ok, false);
  if (!invalidArgs.ok) assert.match(invalidArgs.error, /The arguments of .* are not valid: /);

  const valid = validateAndBuildMcpConfig(draft, { files: { args: '["mcp","--fast"]', env: '{"A":"1"}' } });
  assert.equal(valid.ok, true);
  if (valid.ok) {
    assert.deepEqual(valid.config.servers.files.args, ["mcp", "--fast"]);
    assert.deepEqual(valid.config.servers.files.env, { A: "1" });
  }

  assert.equal(isMcpDraftDirty(saved, draft, {}), false);
  assert.equal(isMcpDraftDirty(saved, draft, { files: { env: "{bad" } }), true);
  const edited = structuredClone(saved);
  edited.servers.files.command = "other";
  assert.equal(isMcpDraftDirty(saved, edited, {}), true);
  assert.equal(isMcpDraftDirty(saved, draft, {}, { name: "srv", command: "", args: "", env: "{}", allow: "" }), true);
});
