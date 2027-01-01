import { createEffect, createMemo, createSignal, onCleanup } from "solid-js";
import { t } from "../../../i18n/translate.ts";
import { errorText } from "../../../lib/errors.ts";
import { omitKey } from "../../../lib/record.ts";
import { visibleTimer } from "../../../lib/visibility.ts";
import type { McpConfig, McpServerConfig, McpStateResponse } from "../../../rpc/wire.ts";
import {
  EMPTY_NEW_SERVER,
  isMcpDraftDirty,
  isNewServerStarted,
  type McpRawServerDraft,
  type NewMcpServer,
  parseArgsText,
  parseEnvJson,
  readNewServer,
  removeMcpServer,
  upsertMcpServer,
  validateAndBuildMcpConfig,
} from "../cards/mcp.ts";

export interface McpSource {
  loadMcp?: () => Promise<McpStateResponse>;
  saveMcp?: (config: McpConfig) => Promise<McpStateResponse>;
  reconnectMcp?: (server?: string) => Promise<McpStateResponse>;
  canManage?: boolean;
}

const LABEL = t("MCP servers");
const CHANGED = t("The draft of the MCP settings has changed. Save it to use it");

/** The MCP servers as they run, and their settings as they are edited. */
export function createMcpDraft(props: McpSource) {
  const [state, setState] = createSignal<McpStateResponse>();
  const [draft, setDraft] = createSignal<McpConfig>({ servers: {} });
  const [typed, setTyped] = createSignal<Record<string, McpRawServerDraft>>({});
  const [newServer, setNewServer] = createSignal(EMPTY_NEW_SERVER);
  const [error, setError] = createSignal("");
  const [notice, setNotice] = createSignal("");
  const [pending, setPending] = createSignal(false);
  const dirty = createMemo(() => isMcpDraftDirty(state()?.config, draft(), typed(), newServer()));

  const apply = (next: McpStateResponse) => {
    setState(next);
    setDraft(structuredClone(next.config));
    setTyped({});
  };
  const request = async (run: () => Promise<void>) => {
    setPending(true);
    setError("");
    setNotice("");
    try {
      await run();
    } catch (reason) {
      setError(errorText(reason));
    } finally {
      setPending(false);
    }
  };
  const refresh = async () => {
    const load = props.loadMcp;
    if (load) await request(async () => apply(await load()));
  };
  const reconnect = async (server?: string) => {
    const send = props.reconnectMcp;
    if (!send) return;
    await request(async () => {
      const { runtime } = await send(server);
      setState((now) => now && { ...now, runtime });
      setNotice(server ? t("Reconnecting {server}", { server }) : t("Reconnecting all MCP servers in use"));
    });
  };
  const save = async () => {
    await request(async () => {
      if (!props.saveMcp || props.canManage === false) throw new Error(t("This connection cannot save MCP settings"));
      if (isNewServerStarted(newServer()))
        throw new Error(t("Add the MCP server you are filling in first, or clear the form"));
      const checked = validateAndBuildMcpConfig(draft(), typed());
      if (!checked.ok) throw new Error(checked.error);
      apply(await props.saveMcp(checked.config));
      setNotice(t("The MCP settings are saved and in use"));
    });
    if (error()) throw new Error(error());
  };

  /** A change of the form can fail, because it reads what was typed. */
  const attempt = (change: () => void) => {
    setError("");
    try {
      change();
    } catch (reason) {
      setError(errorText(reason));
    }
  };
  const edit = (name: string, patch: Partial<McpServerConfig>) => {
    const server = draft().servers[name];
    if (server) setDraft(upsertMcpServer(draft(), name, { ...server, ...patch }));
  };
  return {
    available: () => !!props.loadMcp,
    state,
    draft,
    typed,
    error,
    notice,
    pending,
    refresh,
    reconnect,
    /** Reads the status until no server is connecting any more, for as long as the calling component is shown. */
    followStatus: () =>
      createEffect(() => {
        const load = props.loadMcp;
        if (pending() || !load || !state()?.runtime.servers.some((server) => server.state === "connecting")) return;
        let stale = false;
        const poll = async () => {
          try {
            const { runtime } = await load();
            if (!stale) setState((now) => now && { ...now, runtime });
          } catch {
            if (!stale) stop = visibleTimer(poll, 1000, true);
          }
        };
        let stop = visibleTimer(poll, 500, true);
        onCleanup(() => {
          stale = true;
          stop();
        });
      }),
    edit,
    eagerToolDefinitions: (eager: boolean) => {
      setDraft((current) => {
        const next = { ...current };
        if (eager) next.eager_tool_definitions = true;
        else delete next.eager_tool_definitions;
        return next;
      });
      setNotice(CHANGED);
    },
    /** Keeps the text as it was typed, and takes it over once it can be read. */
    editText: (name: string, field: keyof McpRawServerDraft, text: string) => {
      setTyped((all) => ({ ...all, [name]: { ...all[name], [field]: text } }));
      attempt(() => edit(name, field === "args" ? { args: parseArgsText(text) } : { env: parseEnvJson(text) }));
    },
    enable: (name: string, enabled: boolean) => {
      edit(name, { enabled });
      setNotice(CHANGED);
    },
    remove: (name: string) => {
      setTyped((all) => omitKey(all, name));
      setDraft(removeMcpServer(draft(), name));
      setNotice(CHANGED);
    },
    newServer,
    editNewServer: (patch: Partial<NewMcpServer>) => setNewServer((form) => ({ ...form, ...patch })),
    addServer: () =>
      attempt(() => {
        const { name, server } = readNewServer(newServer(), draft());
        setDraft(upsertMcpServer(draft(), name, server));
        setNewServer(EMPTY_NEW_SERVER);
        setNotice(CHANGED);
      }),
    dirty,
    dirtyLabels: () => (dirty() ? [LABEL] : []),
    saveItems: () => (dirty() ? [{ key: "mcp", label: LABEL, run: save }] : []),
    discard: () => {
      const saved = state();
      if (saved) apply(saved);
      setNewServer(EMPTY_NEW_SERVER);
      setError("");
      setNotice("");
    },
    /** Saving now would mix with the request that is on its way. */
    busy: () => dirty() && pending(),
  };
}

export type McpDraft = ReturnType<typeof createMcpDraft>;
