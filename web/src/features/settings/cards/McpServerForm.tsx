import { Show } from "solid-js";
import { TextRow } from "../../../components/SettingsCard.tsx";
import type { McpDraft } from "../drafts/createMcpDraft.ts";

/** Adds a server to the draft. The bar at the bottom of the page saves it. */
export function McpServerForm(props: { mcp: McpDraft; locked: boolean }) {
  const { draft, newServer, editNewServer, addServer, useExample } = props.mcp;
  return (
    <div class="settings-group">
      <TextRow
        title="服务器名"
        placeholder="服务器名（例如 mytools，不含 '__'）"
        value={newServer().name}
        disabled={props.locked}
        onInput={(name) => editNewServer({ name })}
      />
      <TextRow
        title="命令路径"
        placeholder="命令路径（例如 node 或 npx）"
        value={newServer().command}
        disabled={props.locked}
        onInput={(command) => editNewServer({ command })}
      />
      <TextRow
        title="参数"
        placeholder='参数（JSON 数组，例如 ["server.mjs"]，可留空）'
        value={newServer().args}
        disabled={props.locked}
        onInput={(args) => editNewServer({ args })}
      />
      <TextRow
        title="环境变量"
        placeholder='环境变量 JSON（例如 {"FOO":"bar"}）'
        value={newServer().env}
        disabled={props.locked}
        onInput={(env) => editNewServer({ env })}
      />
      <TextRow
        title="工具白名单"
        placeholder="可选白名单工具（逗号分隔，留空不按白名单过滤）"
        value={newServer().allow}
        disabled={props.locked}
        onInput={(allow) => editNewServer({ allow })}
      />
      <div class="row">
        <Show when={!draft().servers.anode}>
          <button type="button" class="btn-secondary btn-sm" disabled={props.locked} onClick={useExample}>
            添加 Anode 默认示例
          </button>
        </Show>
        <span class="spacer" />
        <button type="button" class="btn-primary btn-sm" disabled={props.locked} onClick={addServer}>
          添加到草稿
        </button>
      </div>
    </div>
  );
}
