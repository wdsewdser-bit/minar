import { For, Show } from "solid-js";
import { ACCENTS, type AccentPref, type ThemePref } from "../prefs.ts";
import { Toggle } from "../ui.tsx";

export interface AppearanceState {
  theme: ThemePref;
  accent: AccentPref;
  time: boolean;
  notify: boolean;
  local: boolean;
}

const THEME_CARDS: ReadonlyArray<{
  id: ThemePref;
  label: string;
  sub: string;
  bg: string;
  surface: string;
  text: string;
  dot: string;
}> = [
  {
    id: "dark",
    label: "曜石暗",
    sub: "Obsidian Dark",
    bg: "#0b0d12",
    surface: "#161a23",
    text: "#eef1f7",
    dot: "#2dd4bf",
  },
  {
    id: "light",
    label: "纸白亮",
    sub: "Ivory Light",
    bg: "#faf9f5",
    surface: "#ffffff",
    text: "#18181b",
    dot: "#0f766e",
  },
  {
    id: "charcoal",
    label: "暖炭暗",
    sub: "Charcoal Dark",
    bg: "#171614",
    surface: "#22201d",
    text: "#f2efe9",
    dot: "#e08a5f",
  },
  {
    id: "system",
    label: "跟随系统",
    sub: "Auto",
    bg: "linear-gradient(135deg,#0b0d12 50%,#faf9f5 50%)",
    surface: "#8b93f8",
    text: "#888",
    dot: "#8b93f8",
  },
];

export function AppearanceSection(props: {
  appearance: AppearanceState;
  hasLocalDrafts: boolean;
  notifyPerm: NotificationPermission | "unsupported";
  onEdit: (patch: Partial<AppearanceState>) => void;
}) {
  return (
    <div class="settings-v2-stack">
      <section class="sv2-card">
        <div class="sv2-card-head">
          <div>
            <h3 class="sv2-card-title">主题与色彩</h3>
            <p class="sv2-card-sub">切换即可实时预览效果，点击底部“保存”后记住本设备偏好。</p>
          </div>
        </div>

        <div class="sv2-theme-grid" role="radiogroup" aria-label="主题">
          <For each={THEME_CARDS}>
            {(t) => (
              <button
                type="button"
                role="radio"
                aria-checked={props.appearance.theme === t.id}
                class={`sv2-theme-card${props.appearance.theme === t.id ? " on" : ""}`}
                onClick={() => props.onEdit({ theme: t.id })}
              >
                <span class="sv2-theme-preview" style={{ background: t.bg }} aria-hidden="true">
                  <span class="sv2-theme-bar" style={{ background: t.surface }} />
                  <span class="sv2-theme-dot" style={{ background: t.dot }} />
                </span>
                <span class="sv2-theme-label">
                  <strong>{t.label}</strong>
                  <small>{t.sub}</small>
                </span>
              </button>
            )}
          </For>
        </div>

        <div class="sv2-card-body">
          <div class="row">
            <div class="row-l">
              <div>强调色</div>
              <div class="row-d">用于主按钮、高亮标签与当前选中项提示。</div>
            </div>
            <div class="settings-accents" role="radiogroup" aria-label="强调色">
              <For each={ACCENTS}>
                {([id, label]) => (
                  <label data-swatch={id}>
                    <input
                      type="radio"
                      name="settings-accent"
                      value={id}
                      checked={props.appearance.accent === id}
                      onChange={() => props.onEdit({ accent: id })}
                    />
                    <span class="settings-swatch" aria-hidden="true" />
                    <span>{label}</span>
                  </label>
                )}
              </For>
            </div>
          </div>
        </div>
      </section>

      <section class="sv2-card">
        <div class="sv2-card-head">
          <div>
            <h3 class="sv2-card-title">消息、草稿与桌面通知</h3>
            <p class="sv2-card-sub">仅保存在当前浏览器本机偏好中。</p>
          </div>
        </div>
        <div class="sv2-card-body">
          <Show when={props.hasLocalDrafts}>
            <div class="row">
              <div class="row-l">
                <div>本机保存文字草稿</div>
                <div class="row-d">
                  仅在此浏览器保存最近 12 个会话的输入草稿（7 天内可恢复，不存附件）；关闭或注销时自动清除。
                </div>
              </div>
              <Toggle
                label="本机保存文字草稿"
                checked={props.appearance.local}
                onChange={(local) => props.onEdit({ local })}
              />
            </div>
          </Show>
          <div class="row">
            <div class="row-l">
              <div>显示消息时间</div>
              <div class="row-d">在每条消息旁按本机时区显示发送时间。</div>
            </div>
            <Toggle label="消息时间" checked={props.appearance.time} onChange={(time) => props.onEdit({ time })} />
          </div>
          <div class="row">
            <div class="row-l">
              <div>后台完成桌面通知</div>
              <div class="row-d">标签页位于后台时，回合完成、失败、需要权限审批或订阅额度快用完时推送浏览器通知。</div>
              <Show when={props.notifyPerm === "denied"}>
                <div class="row-d danger-text">浏览器已拒绝通知权限，请在网站权限设置中允许后再开启。</div>
              </Show>
              <Show when={props.notifyPerm === "unsupported"}>
                <div class="row-d">当前浏览器环境不支持桌面通知。</div>
              </Show>
            </div>
            <Toggle
              label="完成通知"
              checked={props.appearance.notify}
              onChange={(notify) => props.onEdit({ notify })}
            />
          </div>
        </div>
      </section>
    </div>
  );
}
