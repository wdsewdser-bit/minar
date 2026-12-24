import { Show } from "solid-js";
import { NumberRow, SettingsRow, TextRow } from "../../../components/SettingsCard.tsx";
import { Toggle } from "../../../components/Toggle.tsx";
import type { McpDraft } from "../drafts/createMcpDraft.ts";
import { formatMcpStatusText, parseCommaList } from "./mcp.ts";

const INSTRUCTIONS_SHOWN = 280;

/** One MCP server: what it does right now, and its settings in a fold. */
export function McpServerCard(props: { mcp: McpDraft; name: string; locked: boolean }) {
  const { mcp } = props;
  const server = () => mcp.draft().servers[props.name]!;
  const status = () => mcp.state()?.runtime.servers.find((candidate) => candidate.name === props.name);
  return (
    <div class="card" data-mcp-server={props.name}>
      <SettingsRow
        title={
          <>
            <strong>{props.name}</strong> <span class="muted">· {formatMcpStatusText(status())}</span>
          </>
        }
        desc={
          <code>
            {server().command} {server().args.join(" ")}
          </code>
        }
      >
        <Show when={server().enabled}>
          <button
            type="button"
            class="btn-secondary btn-sm"
            disabled={props.locked}
            onClick={() => void mcp.reconnect(props.name)}
          >
            重连
          </button>
        </Show>
        <Toggle
          label={`启用 MCP 服务器 ${props.name}`}
          checked={server().enabled}
          disabled={props.locked}
          onChange={(enabled) => mcp.enable(props.name, enabled)}
        />
      </SettingsRow>

      <details class="advanced inner">
        <summary>参数、环境变量与工具过滤（{status()?.tool_count ?? 0} 个已加载工具）</summary>
        <TextRow
          title="命令"
          desc="启动服务器时执行的程序。"
          value={server().command}
          disabled={props.locked}
          onInput={(command) => mcp.edit(props.name, { command })}
        />
        <TextRow
          title="参数"
          desc="每行一个参数，或填写 JSON 数组。"
          rows={2}
          value={mcp.typed()[props.name]?.args ?? JSON.stringify(server().args)}
          disabled={props.locked}
          onInput={(text) => mcp.editText(props.name, "args", text)}
        />
        <TextRow
          title="环境变量"
          desc="以 JSON 对象填写。"
          rows={3}
          value={mcp.typed()[props.name]?.env ?? JSON.stringify(server().env, null, 2)}
          disabled={props.locked}
          onInput={(text) => mcp.editText(props.name, "env", text)}
        />
        <TextRow
          title="工具白名单"
          desc="逗号分隔。留空不按白名单过滤。"
          value={server().allowed_tools.join(", ")}
          disabled={props.locked}
          onInput={(text) => mcp.edit(props.name, { allowed_tools: parseCommaList(text) })}
        />
        <TextRow
          title="屏蔽工具"
          desc="用逗号分隔工具名。"
          value={server().blocked_tools.join(", ")}
          disabled={props.locked}
          onInput={(text) => mcp.edit(props.name, { blocked_tools: parseCommaList(text) })}
        />
        <NumberRow
          title="超时秒数"
          desc="建议至少 120 秒。"
          min={1}
          max={3600}
          value={server().timeout_secs}
          disabled={props.locked}
          onChange={(timeout_secs) => mcp.edit(props.name, { timeout_secs })}
        />
        <div class="row stack">
          <Show when={status()?.tools.length}>
            <div>
              <div class="row-d">已暴露工具：</div>
              <div class="row-d">
                <code>{status()!.tools.join(", ")}</code>
              </div>
            </div>
          </Show>
          <Show when={status()?.instructions}>
            {(text) => (
              <div>
                <div class="row-d">服务器 instructions 摘要：</div>
                <div class="row-d">
                  {text().slice(0, INSTRUCTIONS_SHOWN)}
                  {text().length > INSTRUCTIONS_SHOWN ? "…" : ""}
                </div>
              </div>
            )}
          </Show>
          <div class="row" style="padding: 8px 0 0; border-bottom: 0;">
            <Show when={props.name === "anode"}>
              <button type="button" class="btn-secondary btn-sm" disabled={props.locked} onClick={mcp.useExample}>
                重置 Anode 默认示例
              </button>
            </Show>
            <span class="spacer" />
            <button
              type="button"
              class="btn-danger-ghost btn-sm"
              disabled={props.locked}
              onClick={() => mcp.remove(props.name)}
            >
              移除服务器
            </button>
          </div>
        </div>
      </details>
    </div>
  );
}
