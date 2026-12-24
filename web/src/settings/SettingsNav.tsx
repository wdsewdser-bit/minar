import { createEffect, For, Show } from "solid-js";

export type SettingsSection =
  "features" | "tiers" | "decision" | "providers" | "mcp" | "devices" | "appearance" | "advanced";

/**
 * 两层：基础层放预设、模型、供应商、设备和外观；其余进“高级”。分区 id 保持稳定以兼容所有深链 /
 * Two tiers: basic holds presets, models, providers, devices and appearance; advanced holds features, automations and MCP.
 */
export const SETTINGS_SECTIONS: Array<[SettingsSection, string]> = [
  ["features", "预设"],
  ["tiers", "模型与档位"],
  ["providers", "供应商与账户"],
  ["devices", "设备与配对"],
  ["appearance", "外观与通用"],
  ["advanced", "功能与上下文"],
  ["decision", "自动化"],
  ["mcp", "MCP 服务器"],
];
export const ADVANCED_SECTIONS: ReadonlySet<SettingsSection> = new Set<SettingsSection>([
  "advanced",
  "decision",
  "mcp",
]);
export const isAdvancedSection = (section: SettingsSection) => ADVANCED_SECTIONS.has(section);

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
        {([id, label]) => (
          <>
            <Show when={id === "advanced"}>
              <span class="nav-group-label" role="presentation">
                高级
              </span>
            </Show>
            <button
              type="button"
              data-section={id}
              data-nav-tier={isAdvancedSection(id) ? "advanced" : "basic"}
              class={props.section === id ? "nav-item on" : "nav-item"}
              aria-current={props.section === id ? "page" : undefined}
              onClick={() => props.onSection(id)}
            >
              {label}
            </button>
          </>
        )}
      </For>
    </nav>
  );
}
