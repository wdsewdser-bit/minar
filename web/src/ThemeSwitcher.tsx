import { For } from "solid-js";
import { setThemePref, themePref, type ThemePref } from "./prefs.ts";

const STUDIO_THEMES: ReadonlyArray<{ id: ThemePref; label: string; bg: string; dot: string }> = [
  { id: "dark", label: "曜石暗 (Obsidian)", bg: "#0f1117", dot: "#2dd4bf" },
  { id: "charcoal", label: "暖炭暗 (Charcoal)", bg: "#1c1b19", dot: "#e88b5a" },
  { id: "light", label: "纸白亮 (Ivory)", bg: "#f5f5f4", dot: "#0d9488" },
];

export function ThemeSwitcher() {
  return (
    <div class="theme-switch" role="radiogroup" aria-label="切换配色主题" title="切换配色主题">
      <For each={STUDIO_THEMES}>
        {(t) => {
          const active = () => themePref() === t.id || (t.id === "dark" && themePref() === "system");
          return (
            <button
              type="button"
              role="radio"
              aria-checked={active()}
              aria-label={t.label}
              title={t.label}
              data-theme-choice={t.id}
              class={`theme-dot${active() ? " active" : ""}`}
              style={{ background: t.bg }}
              onClick={() => setThemePref(t.id)}
            >
              <span style={{ background: t.dot }} aria-hidden="true" />
            </button>
          );
        }}
      </For>
    </div>
  );
}
