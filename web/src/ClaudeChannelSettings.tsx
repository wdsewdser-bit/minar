import { For, Show, createSignal, onMount } from "solid-js";

export type ClaudeChannel = "sdk" | "sdk_harness" | "interactive_cli";

const channels: { id: ClaudeChannel; label: string; detail: string }[] = [
  { id: "sdk", label: "SDK（默认）", detail: "保留目前的 SDK 通道和行为。" },
  { id: "sdk_harness", label: "SDK + 自定义标识", detail: "仍使用 SDK，但以 harness 标识请求，不冒充官方交互式 CLI。" },
  { id: "interactive_cli", label: "交互式 CLI（实验）", detail: "Windows、Python 和官方 Claude CLI；需在独立配置中登录并亲自信任工作目录。仅文本，不回退 SDK。" },
];

export function ClaudeChannelSettings(props: { load: () => Promise<ClaudeChannel>; save: (channel: ClaudeChannel) => Promise<ClaudeChannel>; canManage: boolean }) {
  const [saved, setSaved] = createSignal<ClaudeChannel>();
  const [draft, setDraft] = createSignal<ClaudeChannel>();
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal("");
  onMount(async () => {
    try { const channel = await props.load(); setSaved(channel); setDraft(channel); }
    catch (e) { setError(String(e)); }
  });
  async function apply() {
    const channel = draft();
    if (!channel || busy()) return;
    setBusy(true); setError("");
    try { const result = await props.save(channel); setSaved(result); setDraft(result); }
    catch (e) { setError(String(e)); }
    finally { setBusy(false); }
  }
  return <section>
    <h3 class="group-h">Claude 通道</h3>
    <div class="card">
      <For each={channels}>{(channel) => <label class="row">
        <div class="row-l"><div>{channel.label}</div><div class="row-d">{channel.detail}</div></div>
        <input type="radio" name="claude-channel" value={channel.id} checked={draft() === channel.id}
          disabled={!props.canManage || !saved() || busy()} onChange={() => setDraft(channel.id)} />
      </label>}</For>
      <div class="row"><div class="row-l"><div class="row-d">
        <a href="https://github.com/pingdotgg/t3code/issues/28410" target="_blank" rel="noopener noreferrer">他人实测</a>称自定义标识的 5 小时额度接近交互式；本账号未验证。
        <a href="https://github.com/anthropics/claude-code/issues/107106" target="_blank" rel="noopener noreferrer">官方未表态</a>。有服务条款风险，额度行为随时可能变化。切换对下一回合生效。
      </div></div></div>
      <div class="row"><div class="row-l"><div class="row-d">
        交互式 CLI 权限钩子超时或崩溃时实测仍会执行工具，因此禁用全部工具／MCP。也不支持图片、回合内追加、闪回、分叉、保活、尾部清理或回合内换窗。只在转录写出后显示内容，额度取状态栏，模型列表为静态。
        CLI 可能为长输入加 pasted_content 包装；以 / ! # @ 开头的输入会拒绝。切换到或离开独立 CLI 目录时，旧会话不能跨通道续接。自动化交互可能受服务条款限制，不能保证额度更省或持续可用。
      </div></div>
      <button type="button" class="btn" disabled={!props.canManage || !draft() || draft() === saved() || busy()} onClick={() => void apply()}>保存通道</button></div>
    </div>
    <Show when={error()}><div class="inline-alert" role="alert">{error()}</div></Show>
  </section>;
}
