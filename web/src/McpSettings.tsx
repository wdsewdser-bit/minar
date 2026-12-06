import { createEffect, createMemo, createSignal, For, onCleanup, onMount, Show } from "solid-js";
import {
  ANODE_DEFAULT_SERVER,
  formatMcpStatusText,
  isMcpDraftDirty,
  parseArgsText,
  parseCommaList,
  parseEnvJson,
  removeMcpServer,
  toggleMcpServer,
  upsertMcpServer,
  validateAndBuildMcpConfig,
  validateMcpServerName,
  type McpConfig,
  type McpRawServerDraft,
  type McpServerConfig,
  type McpServerStatus,
  type McpStateResponse,
} from "./mcpCore.ts";
import { Toggle } from "./ui.tsx";

export interface McpSettingsProps {
  load?: () => Promise<McpStateResponse>;
  save?: (config: McpConfig) => Promise<McpStateResponse>;
  reconnect?: (server?: string) => Promise<McpStateResponse>;
  canManage?: boolean;
  onDirtyChange?: (dirty: boolean) => void;
}

export function McpSettings(props: McpSettingsProps) {
  const [state, setState] = createSignal<McpStateResponse>();
  const [draft, setDraft] = createSignal<McpConfig>({ servers: {} });
  const [rawDrafts, setRawDrafts] = createSignal<Record<string, McpRawServerDraft>>({});
  const [error, setError] = createSignal("");
  const [notice, setNotice] = createSignal("");
  const [busy, setBusy] = createSignal(false);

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
  createEffect(() => props.onDirtyChange?.(dirty()));
  onCleanup(() => props.onDirtyChange?.(false));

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
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  onMount(() => void refresh());

  // Poll only while a probe is pending. A poll updates status, never unsaved edits.
  createEffect(() => {
    const current = state();
    const load = props.load;
    if (busy() || !load || !current?.runtime.servers.some(s => s.state === "connecting")) return;
    let stale = false;
    const poll = async () => {
      try {
        const next = await load();
        if (!stale) setState(next);
      } catch {
        if (!stale) timer = setTimeout(poll, 1000);
      }
    };
    let timer = setTimeout(poll, 500);
    onCleanup(() => { stale = true; clearTimeout(timer); });
  });

  const saveConfig = async (next: McpConfig, msg = "已保存并应用 MCP 配置", validateRaw = true) => {
    if (!props.save) return;
    let payload = next;
    if (validateRaw) {
      const validated = validateAndBuildMcpConfig(next, rawDrafts());
      if (!validated.ok) {
        setNotice("");
        setError(validated.error);
        return;
      }
      payload = validated.config;
    }
    setBusy(true);
    setError("");
    setNotice("");
    try {
      const res = await props.save(payload);
      applyResponse(res);
      setNotice(msg);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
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
      setError(e instanceof Error ? e.message : String(e));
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
      void saveConfig(next, "已添加 MCP 服务器 '" + name + "'");
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const statusOf = (name: string): McpServerStatus | undefined =>
    state()?.runtime.servers.find((s) => s.name === name);

  const serverNames = () => Object.keys(draft().servers).sort();

  return (
    <section class="mcp-settings">
      <Show when={error()}>
        <p class="inline-alert" role="alert">{error()}</p>
      </Show>
      <Show when={notice()}>
        <p class="muted" role="status">{notice()}</p>
      </Show>

      <Show when={state()} fallback={<p class="muted">{props.load ? "正在读取 MCP 配置…" : "当前连接不支持 MCP 管理"}</p>}>
        <h3 class="group-h">工具目录</h3>
        <div class="settings-group">
          <div class="row">
            <div class="row-l">
              <div>工具目录指纹（缓存稳定校验）</div>
              <div class="row-d">
                <code>{state()!.runtime.catalog_fingerprint.slice(0, 16)}…</code> · 已注入{" "}
                {state()!.runtime.tools.length} 个 MCP 工具
              </div>
            </div>
            <div class="settings-actions">
              <button type="button" class="btn-secondary btn-sm" disabled={busy()} onClick={() => void reconnect()}>
                全部重连
              </button>
              <button type="button" class="btn-primary btn-sm" disabled={busy() || props.canManage === false} onClick={() => void saveConfig(draft())}>
                {busy() ? "应用中…" : "保存并应用"}
              </button>
            </div>
          </div>
        </div>

        <h3 class="group-h">已配置服务器</h3>
        <p class="row-d">修改服务器参数后，用上方的「保存并应用」提交 MCP 草稿。</p>
        <For each={serverNames()}>
          {(name) => {
            const srv = () => draft().servers[name]!;
            const st = () => statusOf(name);
            return (
              <div class="card" data-mcp-server={name}>
                <div class="row">
                  <div class="row-l">
                    <div>
                      <strong>{name}</strong>{" "}
                      <span class="muted">· {formatMcpStatusText(st())}</span>
                    </div>
                    <div class="row-d">
                      <code>{srv().command} {srv().args.join(" ")}</code>
                    </div>
                  </div>
                  <Show when={srv().enabled}>
                    <button
                      type="button"
                      class="btn-secondary btn-sm"
                      disabled={busy() || props.canManage === false}
                      onClick={() => void reconnect(name)}
                    >
                      重连
                    </button>
                  </Show>
                  <Toggle
                    label={"启用 MCP 服务器 " + name}
                    checked={srv().enabled}
                    disabled={busy() || props.canManage === false}
                    onChange={(v) => {
                      const next = toggleMcpServer(draft(), name, v);
                      setDraft(next);
                      void saveConfig(next, (v ? "已启用 " : "已停用 ") + name);
                    }}
                  />
                </div>

                <details class="advanced inner">
                  <summary>参数、环境变量与工具过滤（{st()?.tool_count ?? 0} 个已加载工具）</summary>
                  <label class="row">
                    <span class="row-l">命令<span class="row-d">启动服务器时执行的程序。</span></span>
                    <input
                      type="text"
                      value={srv().command}
                      disabled={props.canManage === false}
                      onInput={(e) => patchServer(name, { command: e.currentTarget.value })}
                    />
                  </label>
                  <label class="row">
                    <span class="row-l">参数<span class="row-d">每行一个参数，或填写 JSON 数组。</span></span>
                    <textarea
                      class="code-input"
                      rows={2}
                      value={rawDrafts()[name]?.args ?? JSON.stringify(srv().args)}
                      disabled={props.canManage === false}
                      onInput={(e) => {
                        const v = e.currentTarget.value;
                        setRawDrafts((prev) => ({ ...prev, [name]: { ...prev[name], args: v } }));
                        try {
                          patchServer(name, { args: parseArgsText(v) });
                          setError("");
                        } catch (err) {
                          setError(err instanceof Error ? err.message : String(err));
                        }
                      }}
                    />
                  </label>
                  <label class="row">
                    <span class="row-l">环境变量<span class="row-d">以 JSON 对象填写。</span></span>
                    <textarea
                      class="code-input"
                      rows={3}
                      value={rawDrafts()[name]?.env ?? JSON.stringify(srv().env, null, 2)}
                      disabled={props.canManage === false}
                      onInput={(e) => {
                        const v = e.currentTarget.value;
                        setRawDrafts((prev) => ({ ...prev, [name]: { ...prev[name], env: v } }));
                        try {
                          patchServer(name, { env: parseEnvJson(v) });
                          setError("");
                        } catch (err) {
                          setError(err instanceof Error ? err.message : String(err));
                        }
                      }}
                    />
                  </label>
                  <label class="row">
                    <span class="row-l">工具白名单<span class="row-d">逗号分隔。留空不按白名单过滤。</span></span>
                    <input
                      type="text"
                      value={srv().allowed_tools.join(", ")}
                      disabled={props.canManage === false}
                      onInput={(e) => patchServer(name, { allowed_tools: parseCommaList(e.currentTarget.value) })}
                    />
                  </label>
                  <label class="row">
                    <span class="row-l">屏蔽工具<span class="row-d">用逗号分隔工具名。</span></span>
                    <input
                      type="text"
                      value={srv().blocked_tools.join(", ")}
                      disabled={props.canManage === false}
                      onInput={(e) => patchServer(name, { blocked_tools: parseCommaList(e.currentTarget.value) })}
                    />
                  </label>
                  <label class="row">
                    <span class="row-l">超时秒数<span class="row-d">建议至少 120 秒。</span></span>
                    <input
                      class="num"
                      type="number"
                      min="1"
                      max="3600"
                      value={srv().timeout_secs}
                      disabled={props.canManage === false}
                      onInput={(e) => patchServer(name, { timeout_secs: Number(e.currentTarget.value) || 120 })}
                    />
                  </label>
                  <div class="row stack">
                    <Show when={(st()?.tools.length ?? 0) > 0}>
                      <div>
                        <div class="row-d">已暴露工具：</div>
                        <div class="row-d"><code>{st()!.tools.join(", ")}</code></div>
                      </div>
                    </Show>
                    <Show when={st()?.instructions}>
                      <div>
                        <div class="row-d">服务器 instructions 摘要：</div>
                        <div class="row-d">{st()!.instructions!.slice(0, 280)}{st()!.instructions!.length > 280 ? "…" : ""}</div>
                      </div>
                    </Show>
                    <div class="row" style="padding: 8px 0 0; border-bottom: 0;">
                      <Show when={name === "anode"}>
                        <button
                          type="button"
                          class="btn-secondary btn-sm"
                          disabled={busy() || props.canManage === false}
                          onClick={() => {
                            setRawDrafts((prev) => { const n = { ...prev }; delete n.anode; return n; });
                            setDraft(upsertMcpServer(draft(), "anode", structuredClone(ANODE_DEFAULT_SERVER)));
                          }}
                        >
                          重置 Anode 默认示例
                        </button>
                      </Show>
                      <span class="spacer" />
                      <button
                        type="button"
                        class="btn-danger-ghost btn-sm"
                        disabled={busy() || props.canManage === false}
                        onClick={() => {
                          setRawDrafts((prev) => { const n = { ...prev }; delete n[name]; return n; });
                          const next = removeMcpServer(draft(), name);
                          setDraft(next);
                          void saveConfig(next, "已移除 " + name);
                        }}
                      >
                        移除服务器
                      </button>
                    </div>
                  </div>
                </details>
              </div>
            );
          }}
        </For>

        <h3 class="group-h">添加 stdio MCP 服务器</h3>
        <div class="settings-group">
          <label class="row">
            <span class="row-l">服务器名</span>
            <input
              type="text"
              placeholder="服务器名（例如 mytools，不含 '__'）"
              value={newName()}
              disabled={props.canManage === false}
              onInput={(e) => setNewName(e.currentTarget.value)}
            />
          </label>
          <label class="row">
            <span class="row-l">命令路径</span>
            <input
              type="text"
              placeholder="命令路径（例如 node 或 npx）"
              value={newCmd()}
              disabled={props.canManage === false}
              onInput={(e) => setNewCmd(e.currentTarget.value)}
            />
          </label>
          <label class="row">
            <span class="row-l">参数</span>
            <input
              type="text"
              placeholder='参数（JSON 数组，例如 ["server.mjs"]，可留空）'
              value={newArgs()}
              disabled={props.canManage === false}
              onInput={(e) => setNewArgs(e.currentTarget.value)}
            />
          </label>
          <label class="row">
            <span class="row-l">环境变量</span>
            <input
              type="text"
              placeholder='环境变量 JSON（例如 {"FOO":"bar"}）'
              value={newEnv()}
              disabled={props.canManage === false}
              onInput={(e) => setNewEnv(e.currentTarget.value)}
            />
          </label>
          <label class="row">
            <span class="row-l">工具白名单</span>
            <input
              type="text"
              placeholder="可选白名单工具（逗号分隔，留空不按白名单过滤）"
              value={newAllow()}
              disabled={props.canManage === false}
              onInput={(e) => setNewAllow(e.currentTarget.value)}
            />
          </label>
          <div class="row">
            <Show when={!draft().servers["anode"]}>
              <button
                type="button"
                class="btn-secondary btn-sm"
                disabled={busy() || props.canManage === false}
                onClick={() => setDraft(upsertMcpServer(draft(), "anode", structuredClone(ANODE_DEFAULT_SERVER)))}
              >
                添加 Anode 默认示例
              </button>
            </Show>
            <span class="spacer" />
            <button type="button" class="btn-primary btn-sm" disabled={busy() || props.canManage === false} onClick={addServer}>
              添加并保存
            </button>
          </div>
        </div>
      </Show>
    </section>
  );
}
