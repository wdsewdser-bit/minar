import { type JSX, Show } from "solid-js";
import { Icon } from "../components/Icon.tsx";
import { ThemeSwitcher } from "../components/ThemeSwitcher.tsx";
import type { SystemHealthInfo } from "../features/usage/systemHealth.ts";
import { t } from "../i18n/translate.ts";

/** Sidebar foot: health dock, quota card, Settings, and 3-theme switcher. */
export function GlobalActions(props: {
  quota?: JSX.Element;
  health?: SystemHealthInfo | null;
  onOpenHealth?: () => void;
  settingsActive?: boolean;
  onSettings: () => void;
}) {
  return (
    <nav class="global-actions" aria-label={t("Global")}>
      <Show when={props.health}>
        {(h) => (
          <button
            type="button"
            class={`health-dock severity-${h().dockSeverity}`}
            title={h().blockingReason ?? t("Show the disks and the database in the inspector")}
            onClick={() => props.onOpenHealth?.()}
          >
            <span class={`health-dot ${h().dockSeverity}`} aria-hidden="true" />
            <span class="truncate mono">{h().dockSummary}</span>
          </button>
        )}
      </Show>
      {props.quota}
      <div class="foot-bar">
        <button
          type="button"
          class={props.settingsActive ? "nav-item foot-btn on" : "nav-item foot-btn"}
          aria-current={props.settingsActive ? "page" : undefined}
          onClick={props.onSettings}
        >
          <Icon name="gear" size={15} />
          <span>{t("Settings")}</span>
        </button>
        <ThemeSwitcher />
      </div>
    </nav>
  );
}
