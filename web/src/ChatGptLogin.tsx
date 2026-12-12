import { For, Show, createSignal, onCleanup, onMount } from "solid-js";
import { chatGptAuthorizationUrl, chatGptWindowLabel, type ChatGptAccount } from "./chatgptCore.ts";
export type ChatGptAction = (method: string, params?: Record<string, unknown>, refreshOnComplete?: boolean) => Promise<Record<string, unknown>>;
export function ChatGptLogin(props: { action: ChatGptAction; canManage: boolean }) {
  const [busy, setBusy] = createSignal(false);
  const [autoRotate, setAutoRotate] = createSignal(true);
  const [fastMode, setFastMode] = createSignal("team_only");
  const [accounts, setAccounts] = createSignal<ChatGptAccount[]>([]);
  const [message, setMessage] = createSignal("");
  const [url, setUrl] = createSignal("");
  const [code, setCode] = createSignal("");
  let timer: ReturnType<typeof setTimeout> | undefined;
  let disposed = false;
  const stop = () => { clearTimeout(timer); timer = undefined; };
  onCleanup(() => { disposed = true; stop(); });
  const status = async () => {
    const value = await props.action("chatgpt.status", undefined, !!url());
    if (disposed) return;
    setAccounts(Array.isArray(value.accounts) ? value.accounts : []);
    setAutoRotate(value.auto_rotate !== false);
    setFastMode(typeof value.fast_mode === "string" ? value.fast_mode : "team_only");
    const state = String(value.login_state ?? "idle");
    setMessage(state === "complete" ? "ChatGPT 已登录；模型从订阅端点获取。" : state.startsWith("pending_") ? "等待浏览器授权…" : state === "idle" ? (value.logged_in ? "ChatGPT 已登录" : "尚未登录") : state);
    if (state.startsWith("pending_")) timer = setTimeout(() => void status().catch(fail), 2000);
    else {
      setUrl(""); setCode("");
      if (value.logged_in) timer = setTimeout(() => void status().catch(fail), 15000);
    }
  };
  const fail = (error: unknown) => { if (!disposed) { stop(); setMessage(error instanceof Error ? error.message : "ChatGPT 操作失败"); } };
  onMount(() => { if (props.canManage) void status().catch(fail); });
  const run = async (method: "browser" | "device" | "import" | "switch" | "delete", key?: string) => {
    if (busy() || !props.canManage) return;
    setBusy(true); stop(); setUrl(""); setCode(""); setMessage("");
    try {
      const authorizing = method === "browser" || method === "device";
      const value = authorizing ? await props.action("chatgpt.add", { method })
        : await props.action("chatgpt." + method, key ? { key } : undefined);
      if (disposed) return;
      if (authorizing) {
        const target = chatGptAuthorizationUrl(value.authorization_url ?? value.verification_url);
        setUrl(target); setCode(String(value.user_code ?? ""));
        window.open(target, "_blank", "noopener,noreferrer");
      }
      await status();
    } catch (error) { fail(error); }
    finally { if (!disposed) setBusy(false); }
  };
  const changeSetting = async (method: string, params: Record<string, unknown>) => {
    setBusy(true); stop();
    try {
      await props.action(method, params);
      await status();
    } catch (error) { fail(error); }
    finally { if (!disposed) setBusy(false); }
  };
  return <section class="settings-group" aria-label="ChatGPT 订阅登录">
    <h3 class="group-h">ChatGPT Plus / Pro</h3>
    <p class="muted">直接使用本人的订阅，不经过 CLI 或 CPA。非公开接口可能失效；届时请手动改用 CPA 或 API key。</p>
    <p role="status">{message()}</p>
    <Show when={props.canManage} fallback={<p>需要 manage 权限才能登录或管理账户。</p>}>
      <label class="row"><span>自动轮换</span><input type="checkbox" checked={autoRotate()} disabled={busy()} onChange={event => { const enabled = event.currentTarget.checked; event.currentTarget.checked = autoRotate(); void changeSetting("chatgpt.set_auto_rotate", { enabled }); }} /></label>
      <label class="row">
        <div class="row-l"><div>Fast</div><div class="row-d">Fast 约 1.5 倍速，约 2 倍消耗；Team 空间本月使用 Fast 不额外消耗额度，Plus 个人空间会额外消耗。</div></div>
        <select value={fastMode()} disabled={busy()} onChange={event => { const mode = event.currentTarget.value; event.currentTarget.value = fastMode(); void changeSetting("chatgpt.set_fast_mode", { mode }); }}>
          <option value="off">关</option><option value="team_only">仅 Team 号</option><option value="all">所有号</option>
        </select>
      </label>
      <For each={accounts()}>{(account, i) => <div class="row">
        <div class="row-l">
          <div>{account.display_name || account.email || `账号 ${i() + 1}`}{account.space_type === "personal" ? "（个人）" : account.space_type === "team" ? "（Team）" : ""}{account.active ? " · 当前账号" : ""}</div>
          <div class="row-d">{account.space_type === "team" ? "Team" : account.space_type === "personal" ? "个人" : "空间类型未知"}{account.workspace_name ? ` · ${account.workspace_name}` : ""}</div>
          <Show when={account.display_name && account.email}><div class="row-d">{account.email}</div></Show>
          <Show when={account.needs_login}><div class="row-d">此账号需要重新登录，暂不作为自动轮换目标。</div></Show>
          <Show when={account.cooldown_until}>{until => <div class="row-d">冷却至 {new Date(until()).toLocaleString()}{account.cooldown_estimated ? "（本地估计）" : ""}</div>}</Show>
          <div class="row-d chatgpt-quota-windows">
            <span>{chatGptWindowLabel(account, 300)}</span>
            <span>{chatGptWindowLabel(account, 10080)}</span>
          </div>
        </div>
        <div class="settings-actions">
          <button type="button" class="btn-secondary btn-sm" disabled={busy() || (account.active && !account.cooldown_until)} onClick={() => void run("switch", account.key)}>切换</button>
          <button type="button" class="btn-ghost btn-sm" disabled={busy()} onClick={() => {
            if (window.confirm(`删除 ${account.email || account.display_name || `账号 ${i() + 1}`}？`)) void run("delete", account.key);
          }}>删除</button>
        </div>
      </div>}</For>
      <div class="row">
        <div class="row-l"><div>订阅登录</div><div class="row-d">本机使用浏览器登录；远程终端使用设备码。导入只读 ~/.codex/auth.json，与 Codex 共用刷新令牌可能冲突，建议独立登录。</div></div>
        <div class="settings-actions">
          <button type="button" class="btn-primary btn-sm" disabled={busy()} onClick={() => void run("browser")}>用浏览器添加账号</button>
          <button type="button" class="btn-secondary btn-sm" disabled={busy()} onClick={() => void run("device")}>用设备码添加账号</button>
          <button type="button" class="btn-secondary btn-sm" disabled={busy()} onClick={() => void run("import")}>从 Codex 导入</button>
        </div>
      </div>
      <Show when={url()}><p><a href={url()} target="_blank" rel="noopener noreferrer">打开授权页（弹窗被拦截时点此）</a></p></Show>
      <Show when={code()}><p>设备码：<strong class="mono">{code()}</strong></p></Show>
    </Show>
  </section>;
}
