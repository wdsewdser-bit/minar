import { createEffect, For, Show } from "solid-js";
import { SETTINGS_SECTIONS, type SettingsSection } from "../features/settings/settingsIndex.ts";

export function SettingsNav(props: {
  section: SettingsSection;
  onSection: (section: SettingsSection) => void;
  mobile?: boolean;
}) {
  return (
    <nav
      class={props.mobile ? "settings-nav settings-nav-mobile" : "settings-nav"}
      aria-label="设置分区"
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
                高级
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
              {title}
            </button>
          </>
        )}
      </For>
    </nav>
  );
}
