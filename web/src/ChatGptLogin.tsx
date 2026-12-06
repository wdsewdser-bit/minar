import { Show, createSignal, onCleanup, onMount } from "solid-js";
import { chatGptAuthorizationUrl } from "./chatgptCore.ts";
export type ChatGptAction = (method: string, params?: Record<string, unknown>) => Promise<Record<string, unknown>>;
export function ChatGptLogin(props: { action: ChatGptAction; canManage: boolean }) {
  const [busy, setBusy] = createSignal(false);
  const [loggedIn, setLoggedIn] = createSignal(false);
  const [message, setMessage] = createSignal("");
  const [url, setUrl] = createSignal("");
  const [code, setCode] = createSignal("");
  let timer: ReturnType<typeof setTimeout> | undefined;
  let disposed = false;
  const stop = () => { clearTimeout(timer); timer = undefined; };
  onCleanup(() => { disposed = true; stop(); });
  const status = async () => {
    const value = await props.action("chatgpt.status");
    if (disposed) return;
    setLoggedIn(value.logged_in === true);
    const state = String(value.login_state ?? "idle");
    setMessage(state === "complete" ? "ChatGPT 已登录；模型从订阅端点获取。" : state.startsWith("pending_") ? "等待浏览器授权…" : state === "idle" ? (value.logged_in ? "ChatGPT 已登录" : "尚未登录") : state);
    if (state.startsWith("pending_")) timer = setTimeout(() => void status().catch(fail), 2000);
    else { setUrl(""); setCode(""); }
  };
  const fail = (error: unknown) => { if (!disposed) { stop(); setMessage(error instanceof Error ? error.message : "ChatGPT 操作失败"); } };
  onMount(() => { if (props.canManage) void status().catch(fail); });
  const run = async (method: "browser" | "device" | "import" | "logout") => {
    if (busy() || !props.canManage) return;
    setBusy(true); stop(); setUrl(""); setCode(""); setMessage("");
    try {
      const value = method === "import" || method === "logout"
        ? await props.action("chatgpt." + method)
        : await props.action("chatgpt.login", { method });
      if (disposed) return;
      if (method === "browser" || method === "device") {
        const target = chatGptAuthorizationUrl(value.authorization_url ?? value.verification_url);
        setUrl(target); setCode(String(value.user_code ?? ""));
        window.open(target, "_blank", "noopener,noreferrer");
      }
      await status();
    } catch (error) { fail(error); }
    finally { if (!disposed) setBusy(false); }
  };
  return <section class="settings-group" aria-label="ChatGPT 订阅登录">
    <h3 class="group-h">ChatGPT Plus / Pro</h3>
    <p class="muted">直接使用本人的订阅，不经过 CLI 或 CPA。非公开接口可能失效；届时请手动改用 CPA 或 API key。</p>
    <p role="status">{message()}</p>
    <Show when={props.canManage} fallback={<p>需要 manage 权限才能登录或管理账户。</p>}>
      <div class="row">
        <div class="row-l"><div>订阅登录</div><div class="row-d">本机使用浏览器登录；远程终端使用设备码。导入只读 ~/.codex/auth.json，与 Codex 共用刷新令牌可能冲突，建议独立登录。</div></div>
        <div class="settings-actions">
          <button type="button" class="btn-primary btn-sm" disabled={busy()} onClick={() => void run("browser")}>使用 ChatGPT 登录</button>
          <button type="button" class="btn-secondary btn-sm" disabled={busy()} onClick={() => void run("device")}>设备码登录（远程 / 无头）</button>
          <button type="button" class="btn-secondary btn-sm" disabled={busy()} onClick={() => void run("import")}>从 Codex 导入</button>
          <button type="button" class="btn-ghost btn-sm" disabled={busy()} onClick={() => void run("logout")}>{loggedIn() ? "退出登录" : "取消登录 / 清除凭据"}</button>
        </div>
      </div>
      <Show when={url()}><p><a href={url()} target="_blank" rel="noopener noreferrer">打开授权页（弹窗被拦截时点此）</a></p></Show>
      <Show when={code()}><p>设备码：<strong class="mono">{code()}</strong></p></Show>
    </Show>
  </section>;
}
