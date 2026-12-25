import { For, Show } from "solid-js";
import { Choices } from "../../../components/Choices.tsx";
import { SettingsCard, SettingsRow } from "../../../components/SettingsCard.tsx";
import { Toggle } from "../../../components/Toggle.tsx";
import { LANGUAGE_NAMES, LANGUAGES, t } from "../../../i18n/translate.ts";
import { ACCENTS, shownTheme, type ThemePref } from "../../../lib/prefs.ts";
import type { AppearanceDraft } from "../drafts/createAppearanceDraft.ts";

const THEME_CARDS = {
  dark: { label: "曜石暗", sub: "Obsidian Dark", bg: "#0b0d12", surface: "#161a23", dot: "#2dd4bf" },
  light: { label: "纸白亮", sub: "Ivory Light", bg: "#faf9f5", surface: "#ffffff", dot: "#0f766e" },
  charcoal: { label: "暖炭暗", sub: "Charcoal Dark", bg: "#171614", surface: "#22201d", dot: "#e08a5f" },
  system: {
    label: "跟随系统",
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

      <SettingsCard title="主题与色彩" sub="切换即可实时预览效果，点击底部“保存”后记住本设备偏好。">
        <Choices
          label="主题"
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
                  <small>{card.sub}</small>
                </span>
              </>
            );
          }}
        </Choices>

        <div class="settings-card-body">
          <SettingsRow title="强调色" desc="用于主按钮、高亮标签与当前选中项提示。">
            <div class="settings-accents" role="radiogroup" aria-label="强调色">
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

      <SettingsCard title="消息、草稿与桌面通知" sub="仅保存在当前浏览器本机偏好中。">
        <div class="settings-card-body">
          <Show when={canKeepDrafts()}>
            <SettingsRow
              title="本机保存文字草稿"
              desc="仅在此浏览器保存最近 12 个会话的输入草稿（7 天内可恢复，不存附件）；关闭或注销时自动清除。"
            >
              <Toggle label="本机保存文字草稿" checked={current().local} onChange={(local) => edit({ local })} />
            </SettingsRow>
          </Show>
          <SettingsRow title="显示消息时间" desc="在每条消息旁按本机时区显示发送时间。">
            <Toggle label="消息时间" checked={current().time} onChange={(time) => edit({ time })} />
          </SettingsRow>
          <SettingsRow
            title="后台完成桌面通知"
            desc="标签页位于后台时，回合完成、失败、需要权限审批或订阅额度快用完时推送浏览器通知。"
            note={
              <>
                <Show when={permission() === "denied"}>
                  <div class="row-d danger-text">浏览器已拒绝通知权限，请在网站权限设置中允许后再开启。</div>
                </Show>
                <Show when={permission() === "unsupported"}>
                  <div class="row-d">当前浏览器环境不支持桌面通知。</div>
                </Show>
              </>
            }
          >
            <Toggle label="完成通知" checked={current().notify} onChange={(notify) => edit({ notify })} />
          </SettingsRow>
        </div>
      </SettingsCard>
    </div>
  );
}
