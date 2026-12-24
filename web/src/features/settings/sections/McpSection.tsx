import { Show } from "solid-js";
import type { McpStateResponse } from "../../../rpc/wire.ts";
import { McpSettings } from "../cards/McpCard.tsx";
import type { createMcpDraft } from "../drafts/createMcpDraft.ts";

export function McpSettingsSection(props: {
  canManage: boolean;
  model: ReturnType<typeof createMcpDraft>;
  load?: () => Promise<McpStateResponse>;
}) {
  return (
    <div class="settings-v2-stack">
      <Show when={props.canManage} fallback={<p class="muted">查看和编辑 MCP 配置需要管理权限。</p>}>
        <section class="sv2-card sv2-card-embed">
          <McpSettings model={props.model} load={props.load} canManage={props.canManage} />
        </section>
      </Show>
    </div>
  );
}
