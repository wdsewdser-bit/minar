import { createEffect, For, Show } from "solid-js";
import { Icon, type IconName } from "../../components/Icon.tsx";
import { t } from "../../i18n/translate.ts";
import { SETTINGS_SECTIONS, type SettingsSection } from "./settingsIndex.ts";

const ICONS: Record<SettingsSection, IconName> = {
  features: "sliders",
  tiers: "cpu",
  providers: "server",
  devices: "phone",
  appearance: "sun",
  advanced: "gear",
  decision: "clock",
  mcp: "plug",
};

export function SettingsNav(props: {
  section: SettingsSection;
  onSection: (section: SettingsSection) => void;
  mobile?: boolean;
}) {
  return (
    <nav
      class={props.mobile ? "settings-nav settings-nav-mobile" : "settings-nav"}
      aria-label={t("Parts of the settings")}
      ref={(el) => {
        if (!props.mobile) return;
        createEffect(() => {
          const current = el.querySelector<HTMLElement>(`[data-section="${props.section}"]`);
          if (!current || !el.clientWidth) return;
          const { left, right } = current.getBoundingClientRect();
          const bounds = el.getBoundingClientRect();
          if (left < bounds.left) el.scrollLeft += left - bounds.left - 8;
          else if (right > bounds.right) el.scrollLeft += right - bounds.right + 8;
        });
      }}
    >
      <For each={SETTINGS_SECTIONS}>
        {({ id, title, advanced }) => (
          <>
            <Show when={id === "advanced"}>
              <span class="nav-group-label" role="presentation">
                {t("Advanced")}
              </span>
            </Show>
            <button
              type="button"
              data-section={id}
              data-nav-tier={advanced ? "advanced" : "basic"}
              class={props.section === id ? "nav-item on" : "nav-item"}
              aria-current={props.section === id ? "page" : undefined}
              onClick={() => props.onSection(id)}
            >
              <Icon name={ICONS[id]} size={15} />
              <span>{title}</span>
            </button>
          </>
        )}
      </For>
    </nav>
  );
}
