export interface McpServerConfig {
  enabled: boolean;
  command: string;
  args: string[];
  env: Record<string, string>;
  cwd?: string;
  timeout_secs: number;
  allowed_tools: string[];
  blocked_tools: string[];
}

export interface McpConfig {
  servers: Record<string, McpServerConfig>;
}

export type McpConnectionState = "disabled" | "connecting" | "connected" | "disconnected" | "error";

export interface McpServerStatus {
  name: string;
  enabled: boolean;
  state: McpConnectionState;
  error?: string;
  tool_count: number;
  tools: string[];
  instructions?: string;
  pid?: number;
}

export interface McpToolInfo {
  server: string;
  name: string;
  qualified_name: string;
  description: string;
  read_only_hint?: boolean;
  destructive_hint?: boolean;
}

export interface McpRuntimeState {
  servers: McpServerStatus[];
  catalog_fingerprint: string;
  tools: McpToolInfo[];
}

export interface McpStateResponse {
  config: McpConfig;
  runtime: McpRuntimeState;
}

export const ANODE_DEFAULT_SERVER: McpServerConfig = {
  enabled: false,
  command: "D:/Computer Use/Anode/dist/anode.exe",
  args: ["mcp"],
  env: {},
  timeout_secs: 120,
  allowed_tools: [
    "anode_guide",
    "seat_status",
    "seat_lease",
    "seat_capabilities",
    "seat_run",
    "seat_windows",
    "seat_observe",
    "seat_element",
    "seat_wait",
    "seat_screenshot",
    "seat_click",
    "seat_type",
    "seat_key",
    "seat_exec",
    "seat_job",
  ],
  blocked_tools: ["seat_stop", "host_real_input"],
};

export function validateMcpServerName(name: string): string | null {
  const trimmed = name.trim();
  if (!trimmed) return "服务器名称不能为空";
  if (trimmed.includes("__")) return "服务器名称不能包含连续下划线 '__'";
  if (!/^[A-Za-z0-9_-]+$/.test(trimmed)) {
    return "服务器名称只允许 ASCII 字母、数字、'_' 或 '-'";
  }
  return null;
}

export function toggleMcpServer(config: McpConfig, name: string, enabled: boolean): McpConfig {
  const existing = config.servers[name];
  if (!existing) return config;
  return {
    servers: {
      ...config.servers,
      [name]: { ...existing, enabled },
    },
  };
}

export function upsertMcpServer(config: McpConfig, name: string, server: McpServerConfig): McpConfig {
  return {
    servers: {
      ...config.servers,
      [name]: server,
    },
  };
}

export function removeMcpServer(config: McpConfig, name: string): McpConfig {
  const next = { ...config.servers };
  delete next[name];
  return { servers: next };
}

export function parseCommaList(raw: string): string[] {
  return raw
    .split(/[\n,]/)
    .map((s) => s.trim())
    .filter(Boolean);
}

export function parseArgsText(raw: string): string[] {
  const trimmed = raw.trim();
  if (!trimmed) return [];
  if (trimmed.startsWith("[")) {
    const parsed = JSON.parse(trimmed);
    if (!Array.isArray(parsed) || !parsed.every((v) => typeof v === "string")) {
      throw new Error("args JSON 必须是字符串数组");
    }
    return parsed;
  }
  return trimmed.split(/\r?\n/).map((s) => s.trim()).filter(Boolean);
}

export function parseEnvJson(raw: string): Record<string, string> {
  const trimmed = raw.trim();
  if (!trimmed) return {};
  const parsed = JSON.parse(trimmed);
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
    throw new Error("env 必须是 JSON 对象");
  }
  const out: Record<string, string> = {};
  for (const [k, v] of Object.entries(parsed)) {
    if (typeof v !== "string") throw new Error("环境变量 " + k + " 的值必须是字符串");
    out[k] = v;
  }
  return out;
}

export function formatMcpStatusText(status?: McpServerStatus): string {
  if (!status || status.state === "disabled") return "未启用";
  if (status.state === "connecting") return "连接中…";
  if (status.state === "connected") {
    const pid = status.pid ? " · PID " + status.pid : "";
    return "已连接 · " + status.tool_count + " 个工具" + pid;
  }
  if (status.state === "disconnected") {
    return "已断开" + (status.error ? "（" + status.error + "）" : "");
  }
  return "连接失败" + (status.error ? "（" + status.error + "）" : "");
}
