import { Choices } from "./components/Choices.tsx";
import { setThemePref, shownTheme } from "./prefs.ts";

const STUDIO_THEMES = {
  dark: { label: "曜石暗 (Obsidian)", bg: "#0f1117", dot: "#2dd4bf" },
  charcoal: { label: "暖炭暗 (Charcoal)", bg: "#1c1b19", dot: "#e88b5a" },
  light: { label: "纸白亮 (Ivory)", bg: "#f5f5f4", dot: "#0f766e" },
};

export function ThemeSwitcher() {
  return (
    <Choices
      label="切换配色主题"
      class="theme-switch"
      optionClass="theme-dot"
      onClass="active"
      options={["dark", "charcoal", "light"]}
      value={shownTheme()}
      onChange={setThemePref}
      attrs={(id) => {
        const { label, bg } = STUDIO_THEMES[id];
        return { "aria-label": label, title: label, "data-theme-choice": id, style: { background: bg } };
      }}
    >
      {(id) => <span style={{ background: STUDIO_THEMES[id].dot }} aria-hidden="true" />}
    </Choices>
  );
}
