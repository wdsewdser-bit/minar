import { createEffect, createSignal, For, on, Show } from "solid-js";
import { SettingsRow } from "../../components/SettingsCard.tsx";
import { errorText } from "../../lib/errors.ts";
import {
  type AccountCardProps,
  AccountPool,
  authorizationUrl,
  createAccountPool,
  type PoolAccount,
  type PoolStatus,
} from "./AccountPool.tsx";

interface AgyAccount extends PoolAccount {
  slot: string;
  last_error: string | null;
}
interface AgyStatus extends PoolStatus<AgyAccount> {
  authorization_url?: string | null;
  browser_opened_by_cli?: boolean;
  plan_options?: string[];
  plan_max?: number | null;
}

const LOGIN_STATE: Record<string, string> = {
  pending_browser: "已启动 AGY 浏览器登录，请在弹出的 Google 登录页完成授权。",
  pending_manual: "请打开下方 Google 授权页完成登录，并将回调授权码粘贴到输入框提交。",
  pending_plan: "该 Google 账号下有多个 AGY 计划，请在下方选择要绑定的计划。",
  complete: "AGY 账号已添加到本地隔离目录。",
};

export function AgyLogin(props: AccountCardProps) {
  const pool = createAccountPool<AgyStatus>("agy", props);
  const [code, setCode] = createSignal("");
  const [pasting, setPasting] = createSignal(false);
  const [json, setJson] = createSignal("");
  let fileInput: HTMLInputElement | undefined;
  createEffect(on(pool.pending, (pending) => !pending && setCode("")));

  const loginState = () => pool.status()?.login_state ?? "idle";
  const state = () => {
    if (loginState() !== "idle")
      return LOGIN_STATE[loginState()] ?? (loginState().replace(/^failed:\s*/, "") || "AGY 登录失败");
    return pool.status()?.accounts.length
      ? ""
      : "当前使用全局默认 agy 凭据；点击下方按钮用浏览器逐个登录即可开启多号轮换。";
  };
  const loginPage = () => {
    try {
      return authorizationUrl(pool.status()?.authorization_url, "https://accounts.google.com");
    } catch {
      return "";
    }
  };
  /** Named plans, or numbers when the CLI only said how many there are. */
  const plans = () => {
    const status = pool.status();
    if (status?.plan_options?.length) return status.plan_options;
    return Array.from({ length: Math.max(status?.plan_max ?? 0, 1) }, (_, index) => `计划 ${index + 1}`);
  };

  const add = (method: "browser" | "manual") =>
    pool.run(async (call) => void (await call("add", { method })), { login: true });
  const submit = (answer: string, done: string) =>
    pool.run(
      async (call) => {
        await call("submit_code", { code: answer });
        return done;
      },
      { login: true },
    );
  const cancel = () =>
    pool.run(async (call) => {
      await call("cancel_login");
      return "已取消当前 AGY 登录。";
    });
  const importFiles = (list: FileList | null) => {
    const files = [...(list ?? [])];
    // Without this, choosing the same file again would not be a change.
    if (fileInput) fileInput.value = "";
    if (!files.length) return;
    return pool.run(async (call) => {
      const failed: string[] = [];
      for (const file of files) {
        try {
          await call("import", { json: await file.text() });
        } catch (reason) {
          failed.push(`${file.name}: ${errorText(reason)}`);
        }
      }
      const done = files.length - failed.length;
      if (!done) throw new Error(`导入失败：${failed.join("；")}`);
      return failed.length
        ? `成功导入 ${done} 个账号；部分失败：${failed.join("；")}`
        : `已成功导入 ${done} 个 AGY 账号并完成凭证校验。`;
    });
  };
  const importText = () =>
    pool.run(async (call) => {
      await call("import", { json: json().trim() });
      setJson("");
      setPasting(false);
      return "已成功导入 AGY 账号并完成凭证校验。";
    });

  return (
    <AccountPool
      title="AGY 账号池（agy_gateway）"
      sub="每个账号独立隔离在 ~/.harness/agy-accounts/ 下，按 --gemini_dir 切换而不改动 Windows 凭据管理器。未添加任何账号时沿用本机全局 agy 登录。"
      aria-label="AGY 账号池"
      name="AGY"
      pool={pool}
      card={props}
      state={state()}
      rotation="遇到 429 限额或 401 失效时，自动标记当前账号冷却并切换到下一个可用账号，保留全部会话历史。"
      nameOf={(account) => account.email}
      details={(account) => (
        <>
          <div class="row-d mono">槽位：{account().slot}</div>
          <Show when={account().last_error}>
            <div class="row-d">最近错误：{account().last_error}</div>
          </Show>
        </>
      )}
    >
      <SettingsRow
        title="添加 / 重登账号"
        desc="支持浏览器直登、手动粘贴授权码，或直接导入 CPA / AGY 导出的 OAuth JSON 凭证（可一次多选多个文件）。同一邮箱会自动覆盖更新。"
        note={
          <Show when={loginPage()}>
            <p>
              <a href={loginPage()} target="_blank" rel="noopener noreferrer">
                {pool.status()?.browser_opened_by_cli
                  ? "打开 Google 授权页（浏览器未自动弹出时点此）"
                  : "打开 Google 授权页"}
              </a>
            </p>
          </Show>
        }
      >
        <div class="settings-actions">
          <button type="button" class="btn-primary btn-sm" disabled={pool.busy()} onClick={() => void add("browser")}>
            用浏览器添加账号
          </button>
          <button type="button" class="btn-secondary btn-sm" disabled={pool.busy()} onClick={() => void add("manual")}>
            手动粘贴码添加（远程）
          </button>
          <button type="button" class="btn-secondary btn-sm" disabled={pool.busy()} onClick={() => fileInput?.click()}>
            导入 CPA 凭证（JSON）
          </button>
          <button
            type="button"
            class="btn-ghost btn-sm"
            aria-expanded={pasting()}
            disabled={pool.busy()}
            onClick={() => setPasting((open) => !open)}
          >
            {pasting() ? "收起粘贴框" : "粘贴 JSON"}
          </button>
          <input
            ref={fileInput}
            type="file"
            accept=".json,application/json"
            multiple
            hidden
            onChange={(event) => void importFiles(event.currentTarget.files)}
          />
          <Show when={pool.pending()}>
            <button type="button" class="btn-ghost btn-sm" disabled={pool.busy()} onClick={() => void cancel()}>
              取消登录
            </button>
          </Show>
        </div>
      </SettingsRow>
      <Show when={loginState() === "pending_plan"}>
        <SettingsRow title="选择 AGY 计划" desc="请选择此 Google 账号对应的 AGY 计划：">
          <div class="settings-actions">
            <For each={plans()}>
              {(plan, index) => (
                <button
                  type="button"
                  class="btn-primary btn-sm"
                  disabled={pool.busy()}
                  onClick={() => void submit(String(index() + 1), "已选择订阅计划，正在完成登录…")}
                >
                  {plan}
                </button>
              )}
            </For>
          </div>
        </SettingsRow>
      </Show>
      <Show when={loginState() === "pending_manual"}>
        <SettingsRow
          stack
          title="粘贴回调授权码"
          desc="在授权页完成登录后，把页面给出的授权码或完整回调 URL 粘贴到这里。"
        >
          <form
            class="settings-entry"
            onSubmit={(event) => {
              event.preventDefault();
              if (code().trim()) void submit(code().trim(), "已提交授权码，正在等待 AGY 完成凭据落盘…");
            }}
          >
            <input
              aria-label="授权码或回调 URL"
              placeholder="粘贴授权码或回调 URL"
              autocomplete="off"
              value={code()}
              onInput={(event) => setCode(event.currentTarget.value)}
            />
            <button type="submit" class="btn-primary btn-sm" disabled={pool.busy() || !code().trim()}>
              提交授权码
            </button>
          </form>
        </SettingsRow>
      </Show>
      <Show when={pasting()}>
        <SettingsRow
          stack
          title="粘贴 CPA / AGY 凭证 JSON"
          desc="支持 CPA 导出的 antigravity-*.json 或 AGY StoredToken JSON，提交后自动调用 agy 校验并落槽。"
        >
          <textarea
            class="code-input"
            aria-label="凭证 JSON"
            rows={4}
            spellcheck={false}
            placeholder='{"access_token":"...","refresh_token":"...","email":"...","expired":"..."}'
            value={json()}
            onInput={(event) => setJson(event.currentTarget.value)}
          />
          <div class="settings-actions">
            <button
              type="button"
              class="btn-primary btn-sm"
              disabled={pool.busy() || !json().trim()}
              onClick={() => void importText()}
            >
              校验并导入
            </button>
          </div>
        </SettingsRow>
      </Show>
    </AccountPool>
  );
}
