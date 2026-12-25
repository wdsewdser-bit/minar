import { Show } from "solid-js";
import { NumberRow, SettingsRow, TextRow } from "../../../components/SettingsCard.tsx";
import { Toggle } from "../../../components/Toggle.tsx";
import { count, t } from "../../../i18n/translate.ts";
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
            {t("Reconnect")}
          </button>
        </Show>
        <Toggle
          label={t("Use the MCP server {name}", { name: props.name })}
          checked={server().enabled}
          disabled={props.locked}
          onChange={(enabled) => mcp.enable(props.name, enabled)}
        />
      </SettingsRow>

      <details class="advanced inner">
        <summary>
          {count(
            status()?.tool_count ?? 0,
            "Arguments, environment variables and tool filter ({n} tool loaded)",
            "Arguments, environment variables and tool filter ({n} tools loaded)",
          )}
        </summary>
        <TextRow
          title={t("Command")}
          desc={t("The program that starts the server.")}
          value={server().command}
          disabled={props.locked}
          onInput={(command) => mcp.edit(props.name, { command })}
        />
        <TextRow
          title={t("Arguments")}
          desc={t("One per line, or a JSON array.")}
          rows={2}
          value={mcp.typed()[props.name]?.args ?? JSON.stringify(server().args)}
          disabled={props.locked}
          onInput={(text) => mcp.editText(props.name, "args", text)}
        />
        <TextRow
          title={t("Environment variables")}
          desc={t("As a JSON object.")}
          rows={3}
          value={mcp.typed()[props.name]?.env ?? JSON.stringify(server().env, null, 2)}
          disabled={props.locked}
          onInput={(text) => mcp.editText(props.name, "env", text)}
        />
        <TextRow
          title={t("Allowed tools")}
          desc={t("Separated by commas. Empty = all tools are allowed.")}
          value={server().allowed_tools.join(", ")}
          disabled={props.locked}
          onInput={(text) => mcp.edit(props.name, { allowed_tools: parseCommaList(text) })}
        />
        <TextRow
          title={t("Blocked tools")}
          desc={t("Names of tools, separated by commas.")}
          value={server().blocked_tools.join(", ")}
          disabled={props.locked}
          onInput={(text) => mcp.edit(props.name, { blocked_tools: parseCommaList(text) })}
        />
        <NumberRow
          title={t("Time limit in seconds")}
          desc={t("At least 120 seconds is a good choice.")}
          min={1}
          max={3600}
          value={server().timeout_secs}
          disabled={props.locked}
          onChange={(timeout_secs) => mcp.edit(props.name, { timeout_secs })}
        />
        <div class="row stack">
          <Show when={status()?.tools.length}>
            <div>
              <div class="row-d">{t("Tools on offer:")}</div>
              <div class="row-d">
                <code>{status()!.tools.join(", ")}</code>
              </div>
            </div>
          </Show>
          <Show when={status()?.instructions}>
            {(text) => (
              <div>
                <div class="row-d">{t("Instructions of the server, in short:")}</div>
                <div class="row-d">
                  {text().slice(0, INSTRUCTIONS_SHOWN)}
                  {text().length > INSTRUCTIONS_SHOWN ? "…" : ""}
                </div>
              </div>
            )}
          </Show>
          <div class="row mcp-actions">
            <span class="spacer" />
            <button
              type="button"
              class="btn-danger-ghost btn-sm"
              disabled={props.locked}
              onClick={() => mcp.remove(props.name)}
            >
              {t("Remove the server")}
            </button>
          </div>
        </div>
      </details>
    </div>
  );
}
