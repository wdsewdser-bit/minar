import { createEffect, For, onCleanup, onMount, Show } from "solid-js";
import { LoadError } from "../../../components/LoadError.tsx";
import { NumberField } from "../../../components/NumberField.tsx";
import { SettingsRow } from "../../../components/SettingsCard.tsx";
import { Toggle } from "../../../components/ui.tsx";
import { errorText } from "../../../lib/errors.ts";
import { visibleTimer } from "../../../lib/visibility.ts";
import type { McpStateResponse } from "../../../rpc/wire.ts";
import type { createMcpDraft } from "../drafts/createMcpDraft.ts";
import {
  ANODE_DEFAULT_SERVER,
  formatMcpStatusText,
  parseArgsText,
  parseCommaList,
  parseEnvJson,
  removeMcpServer,
  toggleMcpServer,
  upsertMcpServer,
} from "./mcp.ts";

export function McpSettings(props: {
  model: ReturnType<typeof createMcpDraft>;
  load?: () => Promise<McpStateResponse>;
  canManage: boolean;
}) {
  const {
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
  } = props.model;
  onMount(() => {
    if (!pending() && !props.model.dirty()) void refresh();
  });

  // Poll only while a probe is pending. A poll updates status, never unsaved edits.
  createEffect(() => {
    const current = state();
    const load = props.load;
    if (busy() || !load || !current?.runtime.servers.some((s) => s.state === "connecting")) return;
    let stale = false;
    const poll = async () => {
      try {
        const next = await load();
        if (!stale) setState((prev) => (prev ? { ...prev, runtime: next.runtime } : next));
      } catch {
        if (!stale) timer = visibleTimer(poll, 1000, true);
      }
    };
    let timer = visibleTimer(poll, 500, true);
    onCleanup(() => {
      stale = true;
      timer();
    });
  });

  return (
    <section class="mcp-settings">
      <Show when={state() && error()}>
        <p class="inline-alert" role="alert">
          {error()}
        </p>
      </Show>
      <Show when={notice()}>
        <p class="muted" role="status">
          {notice()}
        </p>
      </Show>

      <Show
        when={state()}
        fallback={
          <Show
            when={error()}
            fallback={<p class="muted">{props.load ? "正在读取 MCP 配置…" : "当前连接不支持 MCP 管理"}</p>}
          >
            {(text) => <LoadError message={"MCP 配置读取失败：" + text()} onRetry={() => void refresh()} />}
          </Show>
        }
      >
        <h3 class="group-h">工具目录</h3>
        <div class="settings-group">
          <SettingsRow
            title="工具目录指纹（缓存稳定校验）"
            desc={
              <>
                <code>{state()!.runtime.catalog_fingerprint.slice(0, 16)}…</code> · 已注入{" "}
                {state()!.runtime.tools.length} 个 MCP 工具
              </>
            }
          >
            <div class="settings-actions">
              <button type="button" class="btn-secondary btn-sm" disabled={busy()} onClick={() => void reconnect()}>
                全部重连
              </button>
            </div>
          </SettingsRow>
        </div>

        <h3 class="group-h">已配置服务器</h3>
        <p class="row-d">修改服务器参数后，用底部的「保存」提交 MCP 草稿。</p>
        <For each={serverNames()}>
          {(name) => {
            const srv = () => draft().servers[name]!;
            const st = () => statusOf(name);
            return (
              <div class="card" data-mcp-server={name}>
                <SettingsRow
                  title={
                    <>
                      <strong>{name}</strong> <span class="muted">· {formatMcpStatusText(st())}</span>
                    </>
                  }
                  desc={
                    <code>
                      {srv().command} {srv().args.join(" ")}
                    </code>
                  }
                >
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
                      setNotice("MCP 草稿已修改，保存后生效");
                    }}
                  />
                </SettingsRow>

                <details class="advanced inner">
                  <summary>参数、环境变量与工具过滤（{st()?.tool_count ?? 0} 个已加载工具）</summary>
                  <SettingsRow
                    title="命令"
                    desc="启动服务器时执行的程序。"
                    field={(id) => (
                      <input
                        id={id}
                        type="text"
                        value={srv().command}
                        disabled={busy() || props.canManage === false}
                        onInput={(e) => patchServer(name, { command: e.currentTarget.value })}
                      />
                    )}
                  />
                  <SettingsRow
                    title="参数"
                    desc="每行一个参数，或填写 JSON 数组。"
                    field={(id) => (
                      <textarea
                        id={id}
                        class="code-input"
                        rows={2}
                        value={rawDrafts()[name]?.args ?? JSON.stringify(srv().args)}
                        disabled={busy() || props.canManage === false}
                        onInput={(e) => {
                          const v = e.currentTarget.value;
                          setRawDrafts((prev) => ({ ...prev, [name]: { ...prev[name], args: v } }));
                          try {
                            patchServer(name, { args: parseArgsText(v) });
                            setError("");
                          } catch (err) {
                            setError(errorText(err));
                          }
                        }}
                      />
                    )}
                  />
                  <SettingsRow
                    title="环境变量"
                    desc="以 JSON 对象填写。"
                    field={(id) => (
                      <textarea
                        id={id}
                        class="code-input"
                        rows={3}
                        value={rawDrafts()[name]?.env ?? JSON.stringify(srv().env, null, 2)}
                        disabled={busy() || props.canManage === false}
                        onInput={(e) => {
                          const v = e.currentTarget.value;
                          setRawDrafts((prev) => ({ ...prev, [name]: { ...prev[name], env: v } }));
                          try {
                            patchServer(name, { env: parseEnvJson(v) });
                            setError("");
                          } catch (err) {
                            setError(errorText(err));
                          }
                        }}
                      />
                    )}
                  />
                  <SettingsRow
                    title="工具白名单"
                    desc="逗号分隔。留空不按白名单过滤。"
                    field={(id) => (
                      <input
                        id={id}
                        type="text"
                        value={srv().allowed_tools.join(", ")}
                        disabled={busy() || props.canManage === false}
                        onInput={(e) => patchServer(name, { allowed_tools: parseCommaList(e.currentTarget.value) })}
                      />
                    )}
                  />
                  <SettingsRow
                    title="屏蔽工具"
                    desc="用逗号分隔工具名。"
                    field={(id) => (
                      <input
                        id={id}
                        type="text"
                        value={srv().blocked_tools.join(", ")}
                        disabled={busy() || props.canManage === false}
                        onInput={(e) => patchServer(name, { blocked_tools: parseCommaList(e.currentTarget.value) })}
                      />
                    )}
                  />
                  <SettingsRow title="超时秒数" desc="建议至少 120 秒。">
                    <NumberField
                      label="超时秒数"
                      min={1}
                      max={3600}
                      value={srv().timeout_secs}
                      disabled={busy() || props.canManage === false}
                      onChange={(n) => patchServer(name, { timeout_secs: n })}
                    />
                  </SettingsRow>
                  <div class="row stack">
                    <Show when={(st()?.tools.length ?? 0) > 0}>
                      <div>
                        <div class="row-d">已暴露工具：</div>
                        <div class="row-d">
                          <code>{st()!.tools.join(", ")}</code>
                        </div>
                      </div>
                    </Show>
                    <Show when={st()?.instructions}>
                      <div>
                        <div class="row-d">服务器 instructions 摘要：</div>
                        <div class="row-d">
                          {st()!.instructions!.slice(0, 280)}
                          {st()!.instructions!.length > 280 ? "…" : ""}
                        </div>
                      </div>
                    </Show>
                    <div class="row" style="padding: 8px 0 0; border-bottom: 0;">
                      <Show when={name === "anode"}>
                        <button
                          type="button"
                          class="btn-secondary btn-sm"
                          disabled={busy() || props.canManage === false}
                          onClick={() => {
                            setRawDrafts((prev) => {
                              const n = { ...prev };
                              delete n.anode;
                              return n;
                            });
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
                          setRawDrafts((prev) => {
                            const n = { ...prev };
                            delete n[name];
                            return n;
                          });
                          const next = removeMcpServer(draft(), name);
                          setDraft(next);
                          setNotice("MCP 草稿已修改，保存后生效");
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
          <SettingsRow
            title="服务器名"
            field={(id) => (
              <input
                id={id}
                type="text"
                placeholder="服务器名（例如 mytools，不含 '__'）"
                value={newName()}
                disabled={busy() || props.canManage === false}
                onInput={(e) => setNewName(e.currentTarget.value)}
              />
            )}
          />
          <SettingsRow
            title="命令路径"
            field={(id) => (
              <input
                id={id}
                type="text"
                placeholder="命令路径（例如 node 或 npx）"
                value={newCmd()}
                disabled={busy() || props.canManage === false}
                onInput={(e) => setNewCmd(e.currentTarget.value)}
              />
            )}
          />
          <SettingsRow
            title="参数"
            field={(id) => (
              <input
                id={id}
                type="text"
                placeholder='参数（JSON 数组，例如 ["server.mjs"]，可留空）'
                value={newArgs()}
                disabled={busy() || props.canManage === false}
                onInput={(e) => setNewArgs(e.currentTarget.value)}
              />
            )}
          />
          <SettingsRow
            title="环境变量"
            field={(id) => (
              <input
                id={id}
                type="text"
                placeholder='环境变量 JSON（例如 {"FOO":"bar"}）'
                value={newEnv()}
                disabled={busy() || props.canManage === false}
                onInput={(e) => setNewEnv(e.currentTarget.value)}
              />
            )}
          />
          <SettingsRow
            title="工具白名单"
            field={(id) => (
              <input
                id={id}
                type="text"
                placeholder="可选白名单工具（逗号分隔，留空不按白名单过滤）"
                value={newAllow()}
                disabled={busy() || props.canManage === false}
                onInput={(e) => setNewAllow(e.currentTarget.value)}
              />
            )}
          />
          <div class="row">
            <Show when={!draft().servers.anode}>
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
            <button
              type="button"
              class="btn-primary btn-sm"
              disabled={busy() || props.canManage === false}
              onClick={addServer}
            >
              添加到草稿
            </button>
          </div>
        </div>
      </Show>
    </section>
  );
}
