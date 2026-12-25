import { Show } from "solid-js";
import { t } from "../../../i18n/translate.ts";
import { McpCard } from "../cards/McpCard.tsx";
import type { McpDraft } from "../drafts/createMcpDraft.ts";

export function McpSection(props: { canManage: boolean; mcp: McpDraft; saving: boolean }) {
  return (
    <div class="settings-stack">
      <Show
        when={props.canManage}
        fallback={<p class="muted">{t("Seeing and changing the MCP settings needs the right to manage.")}</p>}
      >
        <section class="settings-card settings-card-embed">
          <McpCard mcp={props.mcp} saving={props.saving} />
        </section>
      </Show>
    </div>
  );
}
