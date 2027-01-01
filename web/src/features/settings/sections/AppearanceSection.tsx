import { For, type JSX, Show } from "solid-js";
import { Choices } from "../../../components/Choices.tsx";
import { SettingsCard, SettingsRow } from "../../../components/SettingsCard.tsx";
import { Toggle } from "../../../components/Toggle.tsx";
import { LANGUAGE_NAMES, LANGUAGES, t } from "../../../i18n/translate.ts";
import { ACCENTS, SKINS, type SkinPref, shownTheme, type ThemePref } from "../../../lib/prefs.ts";
import type { AppearanceDraft } from "../drafts/createAppearanceDraft.ts";

const THEME_CARDS = {
  dark: { label: t("Obsidian Dark"), sub: "Obsidian Dark", bg: "#141517", surface: "#2c3035", dot: "#4cc9ae" },
  light: { label: t("Ivory Light"), sub: "Ivory Light", bg: "#fdfdfc", surface: "#e1e1dd", dot: "#0f766e" },
  charcoal: { label: t("Charcoal Dark"), sub: "Charcoal Dark", bg: "#1a1917", surface: "#34312d", dot: "#e88b5a" },
  system: {
    label: t("Same as the system"),
    sub: "Auto",
    bg: "linear-gradient(135deg,#141517 50%,#fdfdfc 50%)",
    surface: "#8b93f8",
    dot: "#8b93f8",
  },
};

const THEME_IDS = Object.keys(THEME_CARDS) as ThemePref[];
const SKIN_IDS = SKINS.map(([id]) => id);
const SKIN_LABELS = Object.fromEntries(SKINS) as Record<SkinPref, string>;
const SKIN_PREVIEWS: Record<SkinPref, { surface: string; side: string; ink: string; dot: string }> = {
  classic: { surface: "#141517", side: "#0e0f11", ink: "#ececee", dot: "#4cc9ae" },
  claude: { surface: "#faf9f7", side: "#f4f3ef", ink: "#2e2d2a", dot: "#b55231" },
  chatgpt: { surface: "#ffffff", side: "#f9f9f9", ink: "#212121", dot: "#0d0d0d" },
};

export function AppearanceSection(props: {
  appearance: AppearanceDraft;
  externalTheme?: boolean;
  externalAppearance?: () => JSX.Element;
}) {
  const { current, edit, permission, canKeepDrafts } = props.appearance;
  return (
    <div class="settings-stack">
      <SettingsCard
        title={t("Language")}
        sub={t("This changes the page, not the answers of the model. The page loads again after saving.")}
      >
        <div class="settings-card-body">
          <Choices
            label={t("Language")}
            class="segmented"
            options={LANGUAGES}
            value={current().language}
            onChange={(language) => edit({ language })}
          >
            {(id) => LANGUAGE_NAMES[id]}
          </Choices>
        </div>
      </SettingsCard>
      <Show when={props.externalAppearance}>{(slot) => slot()()}</Show>
      <Show when={!props.externalTheme}>
        <SettingsCard
          title={t("Theme and color")}
          sub={t("Changes show at once. “Save” at the bottom keeps them for this device.")}
        >
          <SettingsRow
            stack
            title={t("Interface style")}
            desc={t("Only changes the visuals. Models, accounts, history and every other control stay the same.")}
          >
            <Choices
              label={t("Interface style")}
              class="settings-skin-grid"
              optionClass="settings-skin-card"
              options={SKIN_IDS}
              value={current().skin}
              onChange={(skin) => edit({ skin })}
            >
              {(id) => {
                const card = SKIN_PREVIEWS[id];
                return (
                  <>
                    <span
                      class="settings-skin-preview"
                      style={{ background: card.surface, color: card.ink }}
                      aria-hidden="true"
                    >
                      <span class="settings-skin-side" style={{ background: card.side }} />
                      <span class="settings-skin-lines">
                        <i />
                        <i />
                        <i />
                      </span>
                      <span class="settings-skin-dot" style={{ background: card.dot }} />
                    </span>
                    <strong>{SKIN_LABELS[id]}</strong>
                  </>
                );
              }}
            </Choices>
          </SettingsRow>
          <Choices
            label={t("Theme")}
            class="settings-theme-grid"
            optionClass="settings-theme-card"
            options={THEME_IDS}
            value={current().theme}
            onChange={(theme) => edit({ theme })}
          >
            {(id) => {
              const card = THEME_CARDS[id];
              return (
                <>
                  <span class="settings-theme-preview" style={{ background: card.bg }} aria-hidden="true">
                    <span class="settings-theme-bar" style={{ background: card.surface }} />
                    <span class="settings-theme-dot" style={{ background: card.dot }} />
                  </span>
                  <span class="settings-theme-label">
                    <strong>{card.label}</strong>
                    <Show when={card.sub !== card.label}>
                      <small>{card.sub}</small>
                    </Show>
                  </span>
                </>
              );
            }}
          </Choices>

          <div class="settings-card-body">
            <SettingsRow title={t("Accent color")} desc={t("For main buttons, marks and the chosen entry.")}>
              <div class="settings-accents" role="radiogroup" aria-label={t("Accent color")}>
                <For each={ACCENTS}>
                  {([id, label]) => (
                    <label>
                      <input
                        type="radio"
                        name="settings-accent"
                        value={id}
                        checked={current().accent === id}
                        onChange={() => edit({ accent: id })}
                      />
                      <span
                        class="settings-swatch"
                        data-theme={shownTheme()}
                        data-skin={current().skin}
                        data-accent={id}
                        aria-hidden="true"
                      />
                      <span>{label}</span>
                    </label>
                  )}
                </For>
              </div>
            </SettingsRow>
          </div>
        </SettingsCard>
      </Show>
      <SettingsCard title={t("Messages, drafts and notifications")} sub={t("Kept only in this browser.")}>
        <div class="settings-card-body">
          <Show when={canKeepDrafts()}>
            <SettingsRow
              title={t("Keep text drafts on this computer")}
              desc={t(
                "Keeps the unsent text of the last 12 sessions in this browser for 7 days, without attachments. Switching this off or logging out deletes it.",
              )}
            >
              <Toggle
                label={t("Keep text drafts on this computer")}
                checked={current().local}
                onChange={(local) => edit({ local })}
              />
            </SettingsRow>
          </Show>
          <SettingsRow
            title={t("Show the time of messages")}
            desc={t("Shows when each message was sent, in the time zone of this computer.")}
          >
            <Toggle label={t("Time of messages")} checked={current().time} onChange={(time) => edit({ time })} />
          </SettingsRow>
          <SettingsRow
            title={t("Notify me when work in the background ends")}
            desc={t(
              "While this tab is in the background, the browser tells you when a turn ends or fails, needs an approval, or when the quota is almost used up.",
            )}
            note={
              <>
                <Show when={permission() === "denied"}>
                  <div class="row-d danger-text">
                    {t("The browser blocks notifications. Allow them in its settings for this site first.")}
                  </div>
                </Show>
                <Show when={permission() === "unsupported"}>
                  <div class="row-d">{t("This browser cannot show notifications.")}</div>
                </Show>
              </>
            }
          >
            <Toggle
              label={t("Notification at the end")}
              checked={current().notify}
              onChange={(notify) => edit({ notify })}
            />
          </SettingsRow>
        </div>
      </SettingsCard>
    </div>
  );
}
