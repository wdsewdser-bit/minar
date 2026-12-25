import { Show } from "solid-js";
import { McpCard } from "../cards/McpCard.tsx";
import type { McpDraft } from "../drafts/createMcpDraft.ts";

export function McpSection(props: { canManage: boolean; mcp: McpDraft; saving: boolean }) {
  return (
    <div class="settings-stack">
      <Show when={props.canManage} fallback={<p class="muted">查看和编辑 MCP 配置需要管理权限。</p>}>
        <section class="settings-card settings-card-embed">
          <McpCard mcp={props.mcp} saving={props.saving} />
        </section>
      </Show>
    </div>
  );
}
