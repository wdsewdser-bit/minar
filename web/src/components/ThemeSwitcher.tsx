import { t } from "../i18n/translate.ts";
import { setThemePref, shownTheme } from "../lib/prefs.ts";
import { Choices } from "./Choices.tsx";

const STUDIO_THEMES = {
  dark: { label: t("Obsidian (dark)"), bg: "#141517", dot: "#4cc9ae" },
  charcoal: { label: t("Charcoal (dark)"), bg: "#1a1917", dot: "#e88b5a" },
  light: { label: t("Ivory (light)"), bg: "#fdfdfc", dot: "#0f766e" },
};

export function ThemeSwitcher() {
  return (
    <Choices
      label={t("Change the theme")}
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
