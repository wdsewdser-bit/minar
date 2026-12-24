import assert from "node:assert/strict";
import { test } from "node:test";
import {
  ANODE_DEFAULT_SERVER,
  formatMcpStatusText,
  isMcpDraftDirty,
  parseArgsText,
  parseCommaList,
  parseEnvJson,
  readNewServer,
  validateAndBuildMcpConfig,
  validateMcpServerName,
} from "../../src/features/settings/cards/mcp.ts";
import type { McpConfig } from "../../src/rpc/wire.ts";

test("anode default config is disabled and matches integration spec", () => {
  assert.equal(ANODE_DEFAULT_SERVER.enabled, false);
  assert.equal(ANODE_DEFAULT_SERVER.command, "anode.exe");
  assert.deepEqual(ANODE_DEFAULT_SERVER.args, ["mcp"]);
  assert.equal(ANODE_DEFAULT_SERVER.timeout_secs, 120);
  assert.ok(ANODE_DEFAULT_SERVER.allowed_tools.includes("seat_status"));
  assert.ok(ANODE_DEFAULT_SERVER.blocked_tools.includes("seat_stop"));
  assert.ok(ANODE_DEFAULT_SERVER.blocked_tools.includes("host_real_input"));
});

test("the form for a new server is read, or says what is wrong with it", () => {
  const config: McpConfig = { servers: { anode: ANODE_DEFAULT_SERVER } };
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
  refused({ name: "anode" }, /'anode' 已存在/);
  refused({ command: " " }, /启动命令不能为空/);
  refused({ env: '{"A":1}' }, /环境变量 A 的值必须是字符串/);
});

test("server names, lists and the status text are read and written as people type and read them", () => {
  assert.equal(validateMcpServerName("anode"), null);
  assert.ok(validateMcpServerName("bad__name"));
  assert.ok(validateMcpServerName(""));

  assert.deepEqual(parseArgsText('["mcp", "--dev"]'), ["mcp", "--dev"]);
  assert.deepEqual(parseCommaList("seat_status, seat_click\nseat_type"), ["seat_status", "seat_click", "seat_type"]);
  assert.deepEqual(parseEnvJson('{"FOO":"bar"}'), { FOO: "bar" });

  assert.match(
    formatMcpStatusText({ name: "anode", enabled: true, state: "connected", tool_count: 15, tools: [], pid: 42 }),
    /已连接 · 15 个工具 · PID 42/,
  );
  assert.equal(
    formatMcpStatusText({ name: "anode", enabled: false, state: "disabled", tool_count: 0, tools: [] }),
    "未启用",
  );
});

test("wrong arguments or variables are refused, and an edit is noticed", () => {
  const saved: McpConfig = { servers: { anode: { ...ANODE_DEFAULT_SERVER } } };
  const draft = structuredClone(saved);

  const invalidEnv = validateAndBuildMcpConfig(draft, { anode: { env: "{bad json" } });
  assert.equal(invalidEnv.ok, false);
  if (!invalidEnv.ok) assert.match(invalidEnv.error, /环境变量无效/);

  const invalidArgs = validateAndBuildMcpConfig(draft, { anode: { args: '["unclosed' } });
  assert.equal(invalidArgs.ok, false);
  if (!invalidArgs.ok) assert.match(invalidArgs.error, /参数无效/);

  const valid = validateAndBuildMcpConfig(draft, { anode: { args: '["mcp","--fast"]', env: '{"A":"1"}' } });
  assert.equal(valid.ok, true);
  if (valid.ok) {
    assert.deepEqual(valid.config.servers.anode.args, ["mcp", "--fast"]);
    assert.deepEqual(valid.config.servers.anode.env, { A: "1" });
  }

  assert.equal(isMcpDraftDirty(saved, draft, {}), false);
  assert.equal(isMcpDraftDirty(saved, draft, { anode: { env: "{bad" } }), true);
  const edited = structuredClone(saved);
  edited.servers.anode.command = "custom-anode";
  assert.equal(isMcpDraftDirty(saved, edited, {}), true);
  assert.equal(isMcpDraftDirty(saved, draft, {}, { name: "srv", command: "", args: "", env: "{}", allow: "" }), true);
});
