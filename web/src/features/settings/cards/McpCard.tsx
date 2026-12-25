import { For, onMount, Show } from "solid-js";
import { LoadError } from "../../../components/LoadError.tsx";
import { SettingsRow } from "../../../components/SettingsCard.tsx";
import type { McpDraft } from "../drafts/createMcpDraft.ts";
import { McpServerCard } from "./McpServerCard.tsx";
import { McpServerForm } from "./McpServerForm.tsx";

/** The MCP servers whose tools the model can use. */
export function McpCard(props: { mcp: McpDraft; saving: boolean }) {
  const { mcp } = props;
  const locked = () => props.saving || mcp.pending();
  const names = () => Object.keys(mcp.draft().servers).sort();
  onMount(() => {
    if (!mcp.pending() && !mcp.dirty()) void mcp.refresh();
  });
  mcp.followStatus();

  const waiting = () => (
    <Show
      when={mcp.error()}
      fallback={<p class="muted">{mcp.available() ? "正在读取 MCP 配置…" : "当前连接不支持 MCP 管理"}</p>}
    >
      {(text) => <LoadError message={`MCP 配置读取失败：${text()}`} onRetry={() => void mcp.refresh()} />}
    </Show>
  );
  return (
    <section class="mcp-settings">
      <Show when={mcp.state() && mcp.error()}>
        <p class="inline-alert" role="alert">
          {mcp.error()}
        </p>
      </Show>
      <Show when={mcp.notice()}>
        <p class="muted" role="status">
          {mcp.notice()}
        </p>
      </Show>
      <Show when={mcp.state()?.config_error}>
        {(reason) => (
          <p class="inline-alert" role="alert">
            已保存的 MCP 配置读不出来，所以没有启动任何 MCP 服务器（{reason()}）。保存新配置后，旧内容会另存在数据库里。
          </p>
        )}
      </Show>
      <Show when={mcp.state()?.runtime} fallback={waiting()}>
        {(runtime) => (
          <>
            <h3 class="group-h">工具目录</h3>
            <div class="settings-group">
              <SettingsRow
                title="工具目录指纹（缓存稳定校验）"
                desc={
                  <>
                    <code>{runtime().catalog_fingerprint.slice(0, 16)}…</code> · 已注入 {runtime().tools.length} 个 MCP
                    工具
                  </>
                }
              >
                <div class="settings-actions">
                  <button
                    type="button"
                    class="btn-secondary btn-sm"
                    disabled={locked()}
                    onClick={() => void mcp.reconnect()}
                  >
                    全部重连
                  </button>
                </div>
              </SettingsRow>
            </div>

            <h3 class="group-h">已配置服务器</h3>
            <p class="row-d">修改服务器参数后，用底部的「保存」提交 MCP 草稿。</p>
            <For each={names()}>{(name) => <McpServerCard mcp={mcp} name={name} locked={locked()} />}</For>

            <h3 class="group-h">添加 stdio MCP 服务器</h3>
            <McpServerForm mcp={mcp} locked={locked()} />
          </>
        )}
      </Show>
    </section>
  );
}
