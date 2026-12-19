import { Show } from "solid-js";
import { McpSettings, type createMcpDraft } from "../McpSettings.tsx";
import type { McpStateResponse } from "../mcpCore.ts";

export function McpSettingsSection(props: {
  canManage: boolean;
  model: ReturnType<typeof createMcpDraft>;
  load?: () => Promise<McpStateResponse>;
  onSave: () => void;
}) {
  return (
    <div class="settings-v2-stack">
      <Show when={props.canManage} fallback={<p class="muted">查看和编辑 MCP 配置需要管理权限。</p>}>
        <section class="sv2-card sv2-card-embed">
          <McpSettings model={props.model} onSave={props.onSave} load={props.load} canManage={props.canManage} />
        </section>
      </Show>
    </div>
  );
}
