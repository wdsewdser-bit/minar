import { For, Show } from "solid-js";
import { Choices } from "../../../components/Choices.tsx";
import { SettingsCard, SettingsRow } from "../../../components/SettingsCard.tsx";
import { Toggle } from "../../../components/Toggle.tsx";
import { LANGUAGE_NAMES, LANGUAGES, t } from "../../../i18n/translate.ts";
import { ACCENTS, shownTheme, type ThemePref } from "../../../lib/prefs.ts";
import type { AppearanceDraft } from "../drafts/createAppearanceDraft.ts";

const THEME_CARDS = {
  dark: { label: t("Obsidian Dark"), sub: "Obsidian Dark", bg: "#0b0d12", surface: "#161a23", dot: "#2dd4bf" },
  light: { label: t("Ivory Light"), sub: "Ivory Light", bg: "#faf9f5", surface: "#ffffff", dot: "#0f766e" },
  charcoal: { label: t("Charcoal Dark"), sub: "Charcoal Dark", bg: "#171614", surface: "#22201d", dot: "#e08a5f" },
  system: {
    label: t("Same as the system"),
    sub: "Auto",
    bg: "linear-gradient(135deg,#0b0d12 50%,#faf9f5 50%)",
    surface: "#8b93f8",
    dot: "#8b93f8",
  },
};

const THEME_IDS = Object.keys(THEME_CARDS) as ThemePref[];

export function AppearanceSection(props: { appearance: AppearanceDraft }) {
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

      <SettingsCard
        title={t("Theme and color")}
        sub={t("Changes show at once. “Save” at the bottom keeps them for this device.")}
      >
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
                    <span class="settings-swatch" data-theme={shownTheme()} data-accent={id} aria-hidden="true" />
                    <span>{label}</span>
                  </label>
                )}
              </For>
            </div>
          </SettingsRow>
        </div>
      </SettingsCard>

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
