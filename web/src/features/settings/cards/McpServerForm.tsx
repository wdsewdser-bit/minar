import { TextRow } from "../../../components/SettingsCard.tsx";
import { t } from "../../../i18n/translate.ts";
import type { McpDraft } from "../drafts/createMcpDraft.ts";

/** Adds a server to the draft. The bar at the bottom of the page saves it. */
export function McpServerForm(props: { mcp: McpDraft; locked: boolean }) {
  const { newServer, editNewServer, addServer } = props.mcp;
  return (
    <div class="settings-group">
      <TextRow
        title={t("Name of the server")}
        placeholder={t("Name of the server (such as mytools, without '__')")}
        value={newServer().name}
        disabled={props.locked}
        onInput={(name) => editNewServer({ name })}
      />
      <TextRow
        title={t("Path of the command")}
        placeholder={t("Path of the command (such as node or npx)")}
        value={newServer().command}
        disabled={props.locked}
        onInput={(command) => editNewServer({ command })}
      />
      <TextRow
        title={t("Arguments")}
        placeholder={t('Arguments (a JSON array such as ["server.mjs"], may be empty)')}
        value={newServer().args}
        disabled={props.locked}
        onInput={(args) => editNewServer({ args })}
      />
      <TextRow
        title={t("Environment variables")}
        placeholder={t("Environment variables as JSON (such as {example})", { example: '{"FOO":"bar"}' })}
        value={newServer().env}
        disabled={props.locked}
        onInput={(env) => editNewServer({ env })}
      />
      <TextRow
        title={t("Allowed tools")}
        placeholder={t("Allowed tools (optional, separated by commas, empty = all)")}
        value={newServer().allow}
        disabled={props.locked}
        onInput={(allow) => editNewServer({ allow })}
      />
      <div class="row">
        <span class="spacer" />
        <button type="button" class="btn-primary btn-sm" disabled={props.locked} onClick={addServer}>
          {t("Add to the draft")}
        </button>
      </div>
    </div>
  );
}
