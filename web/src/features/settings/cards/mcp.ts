import { count, t } from "../../../i18n/translate.ts";
import { errorText } from "../../../lib/errors.ts";
import { omitKey } from "../../../lib/record.ts";
import type { McpConfig, McpServerConfig, McpServerStatus } from "../../../rpc/wire.ts";

export function validateMcpServerName(name: string): string | null {
  const trimmed = name.trim();
  if (!trimmed) return t("The server needs a name");
  if (trimmed.includes("__")) return t("The name of the server must not contain '__'");
  if (!/^[A-Za-z0-9_-]+$/.test(trimmed)) {
    return t("The name of the server may only contain ASCII letters, digits, '_' and '-'");
  }
  return null;
}

export function upsertMcpServer(config: McpConfig, name: string, server: McpServerConfig): McpConfig {
  return {
    ...config,
    servers: {
      ...config.servers,
      [name]: server,
    },
  };
}

export function removeMcpServer(config: McpConfig, name: string): McpConfig {
  return { ...config, servers: omitKey(config.servers, name) };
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
      throw new Error(t("The JSON of the arguments must be an array of strings"));
    }
    return parsed;
  }
  return trimmed
    .split(/\r?\n/)
    .map((s) => s.trim())
    .filter(Boolean);
}

export function parseEnvJson(raw: string): Record<string, string> {
  const trimmed = raw.trim();
  if (!trimmed) return {};
  const parsed = JSON.parse(trimmed);
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
    throw new Error(t("env must be a JSON object"));
  }
  const out: Record<string, string> = {};
  for (const [k, v] of Object.entries(parsed)) {
    if (typeof v !== "string")
      throw new Error(t("The value of the environment variable {name} must be a string", { name: k }));
    out[k] = v;
  }
  return out;
}

/** The arguments and variables of a server as they were typed. */
export interface McpRawServerDraft {
  args?: string;
  env?: string;
}

/** The form for one more server, as it was typed. */
export interface NewMcpServer {
  name: string;
  command: string;
  args: string;
  env: string;
  allow: string;
}

export const EMPTY_NEW_SERVER: NewMcpServer = { name: "", command: "", args: "", env: "{}", allow: "" };

export function isNewServerStarted(form: NewMcpServer): boolean {
  const { env, ...texts } = form;
  return Object.values(texts).some((text) => !!text.trim()) || !["", "{}"].includes(env.trim());
}

/** Reads the form for one more server, or throws what is wrong with it. */
export function readNewServer(form: NewMcpServer, config: McpConfig): { name: string; server: McpServerConfig } {
  const name = form.name.trim();
  const invalid = validateMcpServerName(name);
  if (invalid) throw new Error(invalid);
  if (config.servers[name]) throw new Error(t("There is already an MCP server '{name}'", { name }));
  const server: McpServerConfig = {
    enabled: true,
    command: form.command.trim(),
    args: parseArgsText(form.args),
    env: parseEnvJson(form.env),
    timeout_secs: 120,
    allowed_tools: parseCommaList(form.allow),
    blocked_tools: [],
  };
  if (!server.command) throw new Error(t("The start command is missing"));
  return { name, server };
}

export function validateAndBuildMcpConfig(
  draft: McpConfig,
  rawDrafts: Record<string, McpRawServerDraft>,
): { ok: true; config: McpConfig } | { ok: false; error: string } {
  const nextServers: Record<string, McpServerConfig> = {};
  for (const [name, srv] of Object.entries(draft.servers)) {
    const command = srv.command.trim();
    if (!command) {
      return { ok: false, error: t("The start command of the MCP server '{name}' is missing", { name }) };
    }
    const raw = rawDrafts[name];
    let args = srv.args;
    if (raw?.args !== undefined) {
      try {
        args = parseArgsText(raw.args);
      } catch (err) {
        return {
          ok: false,
          error: t("The arguments of {name} are not valid: {error}", { name, error: errorText(err) }),
        };
      }
    }
    let env = srv.env;
    if (raw?.env !== undefined) {
      try {
        env = parseEnvJson(raw.env);
      } catch (err) {
        return {
          ok: false,
          error: t("The environment variables of {name} are not valid: {error}", { name, error: errorText(err) }),
        };
      }
    }
    nextServers[name] = { ...srv, command, args, env };
  }
  return { ok: true, config: { ...draft, servers: nextServers } };
}

export function isMcpDraftDirty(
  saved: McpConfig | undefined,
  draft: McpConfig,
  rawDrafts: Record<string, McpRawServerDraft>,
  newServer: NewMcpServer = EMPTY_NEW_SERVER,
): boolean {
  if (!saved) return false;
  for (const [name, raw] of Object.entries(rawDrafts)) {
    if (!(name in draft.servers)) continue;
    if (raw?.args !== undefined || raw?.env !== undefined) return true;
  }
  return JSON.stringify(saved) !== JSON.stringify(draft) || isNewServerStarted(newServer);
}

export function formatMcpStatusText(status?: McpServerStatus): string {
  if (!status || status.state === "disabled") return t("Not in use");
  if (status.state === "connecting") return t("Connecting now…");
  if (status.state === "connected") {
    const pid = status.pid ? " · PID " + status.pid : "";
    return count(status.tool_count, "Connected · {n} tool{pid}", "Connected · {n} tools{pid}", { pid });
  }
  if (status.state === "disconnected") {
    return t("Disconnected{error}", { error: status.error ? t(" ({error})", { error: status.error }) : "" });
  }
  return t("Connection failed{error}", { error: status.error ? t(" ({error})", { error: status.error }) : "" });
}
