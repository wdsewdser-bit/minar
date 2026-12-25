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
  refused({ name: "" }, /名称不能为空/);
  refused({ name: "bad__name" }, /不能包含连续下划线/);
  refused({ name: "files" }, /'files' 已存在/);
  refused({ command: " " }, /启动命令不能为空/);
  refused({ env: '{"A":1}' }, /环境变量 A 的值必须是字符串/);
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
    /已连接 · 15 个工具 · PID 42/,
  );
  assert.equal(
    formatMcpStatusText({ name: "files", enabled: false, state: "disabled", tool_count: 0, tools: [] }),
    "未启用",
  );
});

test("wrong arguments or variables are refused, and an edit is noticed", () => {
  const saved: McpConfig = { servers: { files: { ...FILES } } };
  const draft = structuredClone(saved);

  const invalidEnv = validateAndBuildMcpConfig(draft, { files: { env: "{bad json" } });
  assert.equal(invalidEnv.ok, false);
  if (!invalidEnv.ok) assert.match(invalidEnv.error, /环境变量无效/);

  const invalidArgs = validateAndBuildMcpConfig(draft, { files: { args: '["unclosed' } });
  assert.equal(invalidArgs.ok, false);
  if (!invalidArgs.ok) assert.match(invalidArgs.error, /参数无效/);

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
