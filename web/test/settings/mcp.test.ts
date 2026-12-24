import assert from "node:assert/strict";
import test from "node:test";
import {
  ANODE_DEFAULT_SERVER,
  formatMcpStatusText,
  parseArgsText,
  parseCommaList,
  parseEnvJson,
  toggleMcpServer,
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

test("toggle and validation enforce clean MCP server names and parsing", () => {
  const cfg: McpConfig = { servers: { anode: { ...ANODE_DEFAULT_SERVER } } };
  const toggled = toggleMcpServer(cfg, "anode", true);
  assert.equal(toggled.servers.anode.enabled, true);
  assert.equal(cfg.servers.anode.enabled, false);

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
