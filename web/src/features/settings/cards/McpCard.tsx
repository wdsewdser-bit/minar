import { For, onMount, Show } from "solid-js";
import { LoadError } from "../../../components/LoadError.tsx";
import { SettingsRow } from "../../../components/SettingsCard.tsx";
import { Toggle } from "../../../components/Toggle.tsx";
import { rich, t } from "../../../i18n/translate.ts";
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
      fallback={
        <p class="muted">
          {mcp.available() ? t("Reading the MCP settings…") : t("MCP cannot be managed over this connection")}
        </p>
      }
    >
      {(text) => (
        <LoadError
          message={t("The MCP settings could not be read: {error}", { error: text() })}
          onRetry={() => void mcp.refresh()}
        />
      )}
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
            {t(
              "The saved MCP settings cannot be read, so no MCP server was started ({reason}). When you save new ones, the old content is kept in the database.",
              { reason: reason() },
            )}
          </p>
        )}
      </Show>
      <Show when={mcp.state()?.runtime} fallback={waiting()}>
        {(runtime) => (
          <>
            <h3 class="group-h">{t("Tool catalog")}</h3>
            <div class="settings-group">
              <SettingsRow
                title={t("Always include MCP tool definitions")}
                desc={t(
                  "By default MCP tools are discovered on demand. Turn this on for compatibility with eager tool loading.",
                )}
              >
                <Toggle
                  label={t("Always include MCP tool definitions")}
                  checked={mcp.draft().eager_tool_definitions ?? false}
                  disabled={locked()}
                  onChange={mcp.eagerToolDefinitions}
                />
              </SettingsRow>
              <SettingsRow
                title={t("Fingerprint of the tool catalog (checks that the cache stays valid)")}
                desc={rich("{code} · MCP tools offered: {n}", {
                  code: <code>{runtime().catalog_fingerprint.slice(0, 16)}…</code>,
                  n: runtime().tools.length,
                })}
              >
                <div class="settings-actions">
                  <button
                    type="button"
                    class="btn-secondary btn-sm"
                    disabled={locked()}
                    onClick={() => void mcp.reconnect()}
                  >
                    {t("Reconnect all")}
                  </button>
                </div>
              </SettingsRow>
            </div>

            <h3 class="group-h">{t("Servers that are set up")}</h3>
            <p class="row-d">
              {t("After changing a server, save the draft of the MCP settings with “Save” at the bottom.")}
            </p>
            <For each={names()}>{(name) => <McpServerCard mcp={mcp} name={name} locked={locked()} />}</For>

            <h3 class="group-h">{t("Add an MCP server (stdio)")}</h3>
            <McpServerForm mcp={mcp} locked={locked()} />
          </>
        )}
      </Show>
    </section>
  );
}
