import { For, Show } from "solid-js";
import { Icon } from "../components/Icon.tsx";
import { Sheet } from "../components/Sheet.tsx";
import { SessionControls } from "../features/composer/SessionControls.tsx";
import { QuotaDetails } from "../features/usage/QuotaDetails.tsx";
import { rich, t } from "../i18n/translate.ts";
import { connectionLabel } from "../lib/labels.ts";
import { useApp } from "./context.ts";
import { SessionNav } from "./SessionNav.tsx";
import { StopButton } from "./StopButton.tsx";
import { titleDetails } from "./titleDetails.tsx";

/** What a phone shows in sheets: the sessions, the controls of the open one, and the quotas. */
export function Sheets() {
  const app = useApp();
  const {
    activeSession,
    controls,
    ledgerCount,
    openInspectorTab,
    openSubagentList,
    quotaProps,
    setSheet,
    sheet,
    state,
    subagents,
  } = app;
  return (
    <>
      <Show when={sheet() === "sessions"}>
        <Sheet title={t("Sessions")} onClose={() => setSheet(null)}>
          <SessionNav />
        </Sheet>
      </Show>
      <Show when={sheet() === "controls"}>
        <Sheet title={t("Session options")} onClose={() => setSheet(null)}>
          <SessionControls layout="sheet" {...controls} />
          <div class="sheet-row">
            <span class="sheet-k">{t("This turn")}</span>
            <div class="sheet-v">
              <StopButton class="touch" />
            </div>
          </div>
          <Show when={subagents.subagentCount() > 0}>
            <button
              type="button"
              class="sheet-row link"
              onClick={() => {
                setSheet(null);
                openSubagentList();
              }}
            >
              <span class="sheet-k">{t("Subagents")}</span>
              <span class="sheet-v muted">
                {t("{running} running · {total} in all ", {
                  running: subagents.runningSubagents(),
                  total: subagents.subagentCount(),
                })}
                <Icon name="chevron" size={15} />
              </span>
            </button>
          </Show>
          <button
            type="button"
            class="sheet-row link"
            onClick={() => {
              setSheet(null);
              openInspectorTab("ledger");
            }}
          >
            <span class="sheet-k">{t("Ledger")}</span>
            <span class="sheet-v muted">
              {rich("{total} {icon}", { total: ledgerCount(), icon: <Icon name="chevron" size={15} /> })}
            </span>
          </button>
          <button type="button" class="sheet-row link" onClick={() => setSheet("quota")}>
            <span class="sheet-k">{t("Quota and cache")}</span>
            <span class="sheet-v muted">
              {connectionLabel(state().connection.status)} <Icon name="chevron" size={15} />
            </span>
          </button>
          <Show when={activeSession()}>
            <details class="sheet-details">
              <summary>{t("Session details")}</summary>
              <div class="quota-details">
                <For each={titleDetails(app)}>
                  {([k, v]) => (
                    <div class="kv">
                      <span>{k}</span>
                      <b class="kv-v wrap">{v}</b>
                    </div>
                  )}
                </For>
              </div>
            </details>
          </Show>
        </Sheet>
      </Show>
      <Show when={sheet() === "quota"}>
        <Sheet title={t("Quota and cache")} onBack={() => setSheet("controls")} onClose={() => setSheet(null)}>
          <QuotaDetails {...quotaProps()} />
        </Sheet>
      </Show>
    </>
  );
}
