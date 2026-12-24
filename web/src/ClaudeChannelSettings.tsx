import { For, onMount, Show } from "solid-js";
import { LoadError } from "./components/LoadError.tsx";
import { SettingsRow } from "./components/SettingsCard.tsx";
import { createSettingsDraft } from "./settingsDraft.ts";

export function createChannelDraft(
  load: () => Promise<ClaudeChannel> | undefined,
  save: (channel: ClaudeChannel) => Promise<ClaudeChannel>,
) {
  return createSettingsDraft({
    key: "claude_channel",
    label: "Claude 通道",
    canSave: () => true,
    load: () => load()?.then((channel) => ({ channel })),
    persist: async ({ channel }) => ({ channel: await save(channel) }),
  });
}

export type ClaudeChannel = "sdk" | "sdk_harness" | "interactive_cli";

const channels: { id: ClaudeChannel; label: string; detail: string }[] = [
  { id: "sdk", label: "SDK（默认）", detail: "保留目前的 SDK 通道和行为。" },
  { id: "sdk_harness", label: "SDK + 自定义标识", detail: "仍使用 SDK，但以 harness 标识请求，不冒充官方交互式 CLI。" },
  {
    id: "interactive_cli",
    label: "交互式 CLI（实验）",
    detail:
      "Windows、Python 和官方 Claude CLI；需在独立配置中登录并亲自信任工作目录。工具与 SDK 通道一样走 Harness，不回退 SDK。",
  },
];

export function ClaudeChannelSettings(props: {
  state: ReturnType<typeof createChannelDraft>;
  canManage: boolean;
  saving: boolean;
}) {
  const { draft, edit, error } = props.state;
  onMount(() => void props.state.load());
  return (
    <section>
      <h3 class="group-h">Claude 通道</h3>
      <div class="settings-group">
        <For each={channels}>
          {(channel) => (
            <SettingsRow
              title={channel.label}
              desc={channel.detail}
              field={(id) => (
                <input
                  id={id}
                  type="radio"
                  name="claude-channel"
                  value={channel.id}
                  checked={draft()?.channel === channel.id}
                  disabled={!props.canManage || !draft() || props.saving}
                  onChange={() => edit({ channel: channel.id })}
                />
              )}
            />
          )}
        </For>
        <div class="row">
          <div class="row-l">
            <div class="row-d">
              <a href="https://github.com/pingdotgg/t3code/issues/28410" target="_blank" rel="noopener noreferrer">
                他人实测
              </a>
              称自定义标识的 5 小时额度接近交互式；本账号未验证。
              <a
                href="https://github.com/anthropics/claude-code/issues/107106"
                target="_blank"
                rel="noopener noreferrer"
              >
                官方未表态
              </a>
              。有服务条款风险，额度行为随时可能变化。保存后，对下一回合生效。
            </div>
          </div>
        </div>
        <div class="row">
          <div class="row-l">
            <div class="row-d">
              交互式 CLI 只开放 Harness 工具（权限仍由 Harness 校验），CLI
              内置工具关闭。不支持图片、回合内追加、闪回、分叉、保活、尾部清理或回合内换窗。只在转录写出后显示内容，额度取状态栏，模型列表为静态。
              CLI 可能为长输入加 pasted_content 包装；以 / ! # @ 开头的输入会拒绝。切换到或离开独立 CLI
              目录时，旧会话不能跨通道续接。自动化交互可能受服务条款限制，不能保证额度更省或持续可用。
            </div>
          </div>
        </div>
      </div>
      <Show when={error()}>
        <Show
          when={draft()}
          fallback={<LoadError message={"读取失败：" + error()} onRetry={() => void props.state.load()} />}
        >
          <p class="inline-alert" role="alert">
            {error()}
          </p>
        </Show>
      </Show>
    </section>
  );
}
