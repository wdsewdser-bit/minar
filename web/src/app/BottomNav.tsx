import { Show } from "solid-js";
import { Icon } from "../components/Icon.tsx";
import { t } from "../i18n/translate.ts";
import { inspectorOpenPref, inspectorTabPref } from "../lib/prefs.ts";
import { useApp } from "./context.ts";

/** The main ways through the app on a phone. */
export function BottomNav() {
  const {
    closeInspector,
    leaveSettings,
    ledgerCount,
    openSettings,
    setSheet,
    sheet,
    subagents,
    toggleLedger,
    toggleSubagentList,
    view,
  } = useApp();
  return (
    <nav class="bottom-nav" aria-label={t("Main navigation")}>
      <button
        type="button"
        class="bottom-nav-item"
        aria-current={view() === "chat" && !sheet() && !inspectorOpenPref() ? "page" : undefined}
        onClick={() =>
          leaveSettings(() => {
            setSheet(null);
            closeInspector();
          })
        }
      >
        <Icon name="chat" size={19} />
        <span>{t("Chat")}</span>
      </button>
      <button
        type="button"
        class="bottom-nav-item"
        aria-current={sheet() === "sessions" ? "page" : undefined}
        onClick={() => setSheet(sheet() === "sessions" ? null : "sessions")}
      >
        <Icon name="menu" size={19} />
        <span>{t("Sessions")}</span>
      </button>
      <Show
        when={subagents.subagentCount() > 0}
        fallback={
          <button
            type="button"
            class="bottom-nav-item"
            disabled={view() !== "chat"}
            aria-current={inspectorOpenPref() ? "page" : undefined}
            onClick={() => {
              setSheet(null);
              toggleLedger();
            }}
          >
            <Icon name="ledger" size={19} />
            <span>{t("Inspector")}</span>
            <Show when={ledgerCount() > 0}>
              <span class="bottom-nav-count">{ledgerCount()}</span>
            </Show>
          </button>
        }
      >
        <button
          type="button"
          class="bottom-nav-item"
          disabled={view() !== "chat"}
          aria-current={inspectorOpenPref() && inspectorTabPref() === "agents" ? "page" : undefined}
          onClick={() => {
            setSheet(null);
            toggleSubagentList();
          }}
        >
          <Icon name="agents" size={19} />
          <span>{t("Subagents")}</span>
          <Show when={subagents.runningSubagents() > 0}>
            <span class="bottom-nav-count is-live">{subagents.runningSubagents()}</span>
          </Show>
        </button>
      </Show>
      <button
        type="button"
        class="bottom-nav-item"
        aria-current={view() === "settings" ? "page" : undefined}
        onClick={() => (view() === "settings" ? leaveSettings() : openSettings())}
      >
        <Icon name="gear" size={19} />
        <span>{t("Settings")}</span>
      </button>
    </nav>
  );
}
