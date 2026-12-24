import { createMemo, createSignal } from "solid-js";
import { errorText } from "../../../lib/errors.ts";
import type { SaveItem } from "../../../lib/fieldDrafts.ts";
import type { McpConfig, McpServerConfig, McpServerStatus, McpStateResponse } from "../../../rpc/wire.ts";
import {
  isMcpDraftDirty,
  type McpRawServerDraft,
  parseArgsText,
  parseCommaList,
  parseEnvJson,
  upsertMcpServer,
  validateAndBuildMcpConfig,
  validateMcpServerName,
} from "../cards/mcp.ts";

interface McpDraftOptions {
  saving: boolean;
  load?: () => Promise<McpStateResponse>;
  save?: (config: McpConfig) => Promise<McpStateResponse>;
  reconnect?: (server?: string) => Promise<McpStateResponse>;
  canManage?: boolean;
}

/** Owned by the settings shell so navigation cannot drop an unfinished form. */
export function createMcpDraft(props: McpDraftOptions) {
  const [state, setState] = createSignal<McpStateResponse>();
  const [draft, setDraft] = createSignal<McpConfig>({ servers: {} });
  const [rawDrafts, setRawDrafts] = createSignal<Record<string, McpRawServerDraft>>({});
  const [error, setError] = createSignal("");
  const [notice, setNotice] = createSignal("");
  const [pending, setBusy] = createSignal(false);
  const busy = () => pending() || props.saving;

  const [newName, setNewName] = createSignal("");
  const [newCmd, setNewCmd] = createSignal("");
  const [newArgs, setNewArgs] = createSignal("");
  const [newEnv, setNewEnv] = createSignal("{}");
  const [newAllow, setNewAllow] = createSignal("");

  const dirty = createMemo(() =>
    isMcpDraftDirty(state()?.config, draft(), rawDrafts(), {
      name: newName(),
      command: newCmd(),
      args: newArgs(),
      env: newEnv(),
      allow: newAllow(),
    }),
  );

  const applyResponse = (res: McpStateResponse) => {
    setState(res);
    setDraft(structuredClone(res.config));
    setRawDrafts({});
  };

  const refresh = async () => {
    if (!props.load) return;
    setBusy(true);
    setError("");
    try {
      applyResponse(await props.load());
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  const saveItem = (): SaveItem => ({
    key: "mcp",
    label: "MCP 服务器",
    run: async () => {
      setBusy(true);
      setError("");
      setNotice("");
      try {
        if (!props.save || props.canManage === false) throw new Error("当前连接不能保存 MCP 配置");
        if (
          newName().trim() ||
          newCmd().trim() ||
          newArgs().trim() ||
          newAllow().trim() ||
          (newEnv().trim() && newEnv().trim() !== "{}")
        ) {
          throw new Error("请先添加或清空正在填写的 MCP 服务器");
        }
        const validated = validateAndBuildMcpConfig(draft(), rawDrafts());
        if (!validated.ok) throw new Error(validated.error);
        applyResponse(await props.save(validated.config));
        setNotice("已保存并应用 MCP 配置");
      } catch (e) {
        setError(errorText(e));
        throw e;
      } finally {
        setBusy(false);
      }
    },
  });
  const discard = () => {
    const current = state();
    if (current) applyResponse(current);
    setNewName("");
    setNewCmd("");
    setNewArgs("");
    setNewEnv("{}");
    setNewAllow("");
    setError("");
    setNotice("");
  };
  const reconnect = async (server?: string) => {
    if (!props.reconnect) return;
    setBusy(true);
    setError("");
    setNotice("");
    try {
      const res = await props.reconnect(server);
      setState((prev) => (prev ? { ...prev, runtime: res.runtime } : res));
      setNotice(server ? "已请求重连 " + server : "已请求重连全部已启用 MCP 服务器");
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  const patchServer = (name: string, patch: Partial<McpServerConfig>) => {
    const cur = draft().servers[name];
    if (!cur) return;
    setDraft(upsertMcpServer(draft(), name, { ...cur, ...patch }));
  };

  const addServer = () => {
    setError("");
    const name = newName().trim();
    const nameErr = validateMcpServerName(name);
    if (nameErr) {
      setError(nameErr);
      return;
    }
    if (draft().servers[name]) {
      setError("MCP 服务器 '" + name + "' 已存在");
      return;
    }
    try {
      const srv: McpServerConfig = {
        enabled: true,
        command: newCmd().trim(),
        args: parseArgsText(newArgs()),
        env: parseEnvJson(newEnv()),
        timeout_secs: 120,
        allowed_tools: parseCommaList(newAllow()),
        blocked_tools: [],
      };
      if (!srv.command) {
        setError("启动命令不能为空");
        return;
      }
      const next = upsertMcpServer(draft(), name, srv);
      setDraft(next);
      setNewName("");
      setNewCmd("");
      setNewArgs("");
      setNewEnv("{}");
      setNewAllow("");
      setNotice("MCP 草稿已修改，保存后生效");
    } catch (e) {
      setError(errorText(e));
    }
  };

  const statusOf = (name: string): McpServerStatus | undefined => state()?.runtime.servers.find((s) => s.name === name);

  const serverNames = () => Object.keys(draft().servers).sort();
  return {
    dirty,
    discard,
    saveItem,
    pending,
    busy,
    refresh,
    reconnect,
    patchServer,
    addServer,
    statusOf,
    serverNames,
    state,
    setState,
    draft,
    setDraft,
    rawDrafts,
    setRawDrafts,
    error,
    setError,
    notice,
    setNotice,
    newName,
    setNewName,
    newCmd,
    setNewCmd,
    newArgs,
    setNewArgs,
    newEnv,
    setNewEnv,
    newAllow,
    setNewAllow,
  };
}
