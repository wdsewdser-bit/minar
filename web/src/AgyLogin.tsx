import { createEffect, createSignal, For, on, Show } from "solid-js";
import { type AgyAccount, agyAuthorizationUrl } from "./agyCore.ts";
import { confirmDialog } from "./components/ConfirmDialog.tsx";
import { LoadError } from "./components/LoadError.tsx";
import { errorText } from "./lib/errors.ts";
import { formatTime } from "./lib/format/time.ts";
import { createPoll } from "./poll.ts";

export type AgyAction = (method: string, params?: Record<string, unknown>) => Promise<Record<string, unknown>>;

const PENDING_POLL_MS = 2000;

export function AgyLogin(props: { action: AgyAction; canManage: boolean }) {
  const [busy, setBusy] = createSignal(false);
  const [loaded, setLoaded] = createSignal(false);
  const [loadError, setLoadError] = createSignal("");
  const [accounts, setAccounts] = createSignal<AgyAccount[]>([]);
  const [autoRotate, setAutoRotate] = createSignal(true);
  const [loginState, setLoginState] = createSignal("idle");
  const [url, setUrl] = createSignal("");
  const [browserOpenedByCli, setBrowserOpenedByCli] = createSignal(false);
  const [planOptions, setPlanOptions] = createSignal<string[]>([]);
  const [planMax, setPlanMax] = createSignal<number>(0);
  const [manualCode, setManualCode] = createSignal("");
  const [showImport, setShowImport] = createSignal(false);
  const [importJson, setImportJson] = createSignal("");
  const [notice, setNotice] = createSignal("");
  let fileInputRef: HTMLInputElement | undefined;

  const isPendingState = (st: string) => st === "pending_browser" || st === "pending_manual" || st === "pending_plan";
  const isPending = () => isPendingState(loginState());

  const apply = (value: Record<string, unknown>) => {
    setAccounts(Array.isArray(value.accounts) ? (value.accounts as AgyAccount[]) : []);
    if (typeof value.auto_rotate === "boolean") setAutoRotate(value.auto_rotate);
    const nextState = typeof value.login_state === "string" ? value.login_state : "idle";
    setLoginState(nextState);
    setBrowserOpenedByCli(value.browser_opened_by_cli === true);
    setPlanOptions(Array.isArray(value.plan_options) ? (value.plan_options as string[]) : []);
    setPlanMax(typeof value.plan_max === "number" ? value.plan_max : 0);
    if (typeof value.authorization_url === "string" && value.authorization_url) {
      try {
        setUrl(agyAuthorizationUrl(value.authorization_url));
      } catch {
        setUrl("");
      }
    } else if (!isPendingState(nextState)) {
      setUrl("");
    }
    if (nextState === "complete") {
      setManualCode("");
      setNotice("AGY 账号已添加到本地隔离目录。");
    } else if (nextState === "pending_plan") {
      setNotice("该 Google 账号下有多个 AGY 计划，请在下方选择要绑定的计划。");
    } else if (nextState.startsWith("failed:")) {
      setNotice(nextState.slice("failed:".length).trim() || "AGY 登录失败");
    }
  };

  const poll = createPoll({
    load: () => props.action("agy.status"),
    apply: (value) => {
      apply(value);
      setLoaded(true);
      setLoadError("");
      return isPending() ? PENDING_POLL_MS : null;
    },
    failed: (error) => setLoadError(errorText(error)),
  });

  createEffect(
    on(
      () => props.canManage,
      (canManage) => {
        if (canManage) void poll.refresh();
      },
    ),
  );

  const importFiles = async (files: FileList | null) => {
    if (!files || files.length === 0) return;
    setBusy(true);
    setNotice("");
    let ok = 0;
    const errors: string[] = [];
    try {
      for (const file of Array.from(files)) {
        try {
          const text = await file.text();
          apply(await props.action("agy.import", { json: text }));
          ok += 1;
        } catch (e) {
          errors.push(`${file.name}: ${errorText(e)}`);
        }
      }
      if (ok > 0 && errors.length === 0) {
        setNotice(`已成功导入 ${ok} 个 AGY 账号并完成凭证校验。`);
      } else if (ok > 0) {
        setNotice(`成功导入 ${ok} 个账号；部分失败：${errors.join("；")}`);
      } else if (errors.length > 0) {
        setNotice(`导入失败：${errors.join("；")}`);
      }
    } finally {
      if (fileInputRef) fileInputRef.value = "";
      setBusy(false);
    }
  };

  const run = async (
    kind: "browser" | "manual" | "import_paste" | "submit" | "plan" | "cancel" | "switch" | "delete" | "auto_rotate",
    arg?: string | boolean,
  ) => {
    setBusy(true);
    setNotice("");
    try {
      if (kind === "browser") {
        const res = await props.action("agy.add", { method: "browser" });
        apply(res);
        setNotice("已启动 AGY 浏览器登录，请在弹出的 Google 登录页完成授权。");
        poll.resume(PENDING_POLL_MS);
      } else if (kind === "manual") {
        const res = await props.action("agy.add", { method: "manual" });
        apply(res);
        setManualCode("");
        setNotice("请打开下方 Google 授权页完成登录，并将回调授权码粘贴到输入框提交。");
        poll.resume(PENDING_POLL_MS);
      } else if (kind === "import_paste") {
        const raw = importJson().trim();
        if (!raw) {
          setNotice("请先粘贴 CPA 或 AGY 导出的 JSON 凭证。");
          return;
        }
        apply(await props.action("agy.import", { json: raw }));
        setImportJson("");
        setShowImport(false);
        setNotice("已成功导入 AGY 账号并完成凭证校验。");
      } else if (kind === "submit") {
        const code = manualCode().trim();
        if (!code) {
          setNotice("请先粘贴回调授权码或完整回调 URL。");
          return;
        }
        const res = await props.action("agy.submit_code", { code });
        apply(res);
        setNotice("已提交授权码，正在等待 AGY 完成凭据落盘…");
        poll.resume(PENDING_POLL_MS);
      } else if (kind === "plan" && typeof arg === "string") {
        const res = await props.action("agy.submit_code", { code: arg });
        apply(res);
        setNotice("已选择订阅计划，正在完成登录…");
        poll.resume(PENDING_POLL_MS);
      } else if (kind === "cancel") {
        poll.stop();
        const res = await props.action("agy.cancel_login");
        apply(res);
        setManualCode("");
        setNotice("已取消当前 AGY 登录。");
      } else if (kind === "switch" && typeof arg === "string") {
        apply(await props.action("agy.switch", { key: arg }));
      } else if (kind === "delete" && typeof arg === "string") {
        apply(await props.action("agy.delete", { key: arg }));
      } else if (kind === "auto_rotate" && typeof arg === "boolean") {
        apply(await props.action("agy.set_auto_rotate", { enabled: arg }));
      }
    } catch (e) {
      setNotice(errorText(e));
      poll.resume();
    } finally {
      setBusy(false);
    }
  };

  return (
    <section class="settings-section" aria-label="AGY 账号池">
      <h3>AGY 账号池（agy_gateway）</h3>
      <p class="row-d">
        每个账号独立隔离在 ~/.harness/agy-accounts/ 下，按 --gemini_dir 切换而不改动 Windows
        凭据管理器。未添加任何账号时沿用本机全局 agy 登录。
      </p>
      <Show when={notice()}>
        <p class="status-note">{notice()}</p>
      </Show>
      <Show when={!props.canManage}>
        <p class="row-d">需要管理权限才能管理 AGY 账号。</p>
      </Show>
      <Show when={props.canManage && loadError()}>
        {(error) => <LoadError message={"AGY 账号读取失败：" + error()} onRetry={() => void poll.refresh()} />}
      </Show>
      <Show when={props.canManage && loaded()}>
        <div class="row">
          <div class="row-l">
            <div>已配置 {accounts().length} 个 AGY 账号</div>
            <div class="row-d">
              {accounts().length === 0
                ? "当前使用全局默认 agy 凭据；点击下方按钮用浏览器逐个登录即可开启多号轮换。"
                : "429 配额耗尽或 401 失效时自动无缝切换到下一个可用账号（保留全部会话历史）。"}
            </div>
          </div>
          <button type="button" class="btn-ghost btn-sm" disabled={busy()} onClick={() => void poll.refresh()}>
            刷新
          </button>
        </div>

        <label class="row">
          <div class="row-l">
            <div>自动轮换账号</div>
            <div class="row-d">遇到 429 限额或 401 失效时，自动标记当前账号冷却并透明切换到下一个可用 AGY 账号。</div>
          </div>
          <input
            type="checkbox"
            checked={autoRotate()}
            disabled={busy()}
            onChange={(e) => void run("auto_rotate", e.currentTarget.checked)}
          />
        </label>

        <For each={accounts()}>
          {(account, i) => (
            <div class="row">
              <div class="row-l">
                <div>
                  {account.email || `账号 ${i() + 1}`}
                  {account.active ? " · 当前使用" : ""}
                </div>
                <div class="row-d mono">槽位：{account.slot}</div>
                <Show when={account.needs_login}>
                  <div class="row-d">此账号凭据已失效，需要重新登录，暂不作为自动轮换目标。</div>
                </Show>
                <Show when={account.cooldown_until}>
                  {(until) => (
                    <div class="row-d">
                      冷却至 {formatTime(until())}
                      {account.cooldown_estimated ? "（本地估计）" : ""}
                    </div>
                  )}
                </Show>
                <Show when={account.last_error}>{(err) => <div class="row-d">最近错误：{err()}</div>}</Show>
              </div>
              <div class="settings-actions">
                <button
                  type="button"
                  class="btn-secondary btn-sm"
                  disabled={busy() || (account.active && !account.cooldown_until && !account.needs_login)}
                  onClick={() => void run("switch", account.key)}
                >
                  切换
                </button>
                <button
                  type="button"
                  class="btn-ghost btn-sm"
                  disabled={busy()}
                  onClick={() =>
                    void confirmDialog({
                      title: `删除 AGY 账号 ${account.email || account.slot}？`,
                      confirm: "删除",
                    }).then((yes) => yes && void run("delete", account.key))
                  }
                >
                  删除
                </button>
              </div>
            </div>
          )}
        </For>

        <div class="row">
          <div class="row-l">
            <div>添加 / 重登账号</div>
            <div class="row-d">
              支持浏览器直登、手动粘贴授权码，或直接导入 CPA / AGY 导出的 OAuth JSON
              凭证（可一次多选多个文件）。同一邮箱会自动覆盖更新。
            </div>
          </div>
          <div class="settings-actions">
            <button type="button" class="btn-primary btn-sm" disabled={busy()} onClick={() => void run("browser")}>
              用浏览器添加账号
            </button>
            <button type="button" class="btn-secondary btn-sm" disabled={busy()} onClick={() => void run("manual")}>
              手动粘贴码添加（远程）
            </button>
            <button type="button" class="btn-secondary btn-sm" disabled={busy()} onClick={() => fileInputRef?.click()}>
              导入 CPA 凭证（JSON）
            </button>
            <button type="button" class="btn-ghost btn-sm" disabled={busy()} onClick={() => setShowImport((v) => !v)}>
              {showImport() ? "收起粘贴框" : "粘贴 JSON"}
            </button>
            <input
              ref={fileInputRef}
              type="file"
              accept=".json,application/json"
              multiple
              style="display:none"
              onChange={(e) => void importFiles(e.currentTarget.files)}
            />
            <Show when={isPending()}>
              <button type="button" class="btn-ghost btn-sm" disabled={busy()} onClick={() => void run("cancel")}>
                取消登录
              </button>
            </Show>
          </div>
        </div>

        <Show when={url()}>
          <p>
            <a href={url()} target="_blank" rel="noopener noreferrer">
              {browserOpenedByCli() ? "打开 Google 授权页（浏览器未自动弹出时点此）" : "打开 Google 授权页"}
            </a>
          </p>
        </Show>

        <Show when={loginState() === "pending_plan"}>
          <div class="row">
            <div class="row-l">
              <div>选择 AGY 计划</div>
              <div class="row-d">请选择此 Google 账号对应的 AGY 计划：</div>
            </div>
            <div class="settings-actions">
              <For
                each={
                  planOptions().length > 0
                    ? planOptions().map((label, idx) => ({ num: String(idx + 1), label }))
                    : Array.from({ length: Math.max(planMax(), 1) }, (_, idx) => ({
                        num: String(idx + 1),
                        label: `计划 ${idx + 1}`,
                      }))
                }
              >
                {(opt) => (
                  <button
                    type="button"
                    class="btn-primary btn-sm"
                    disabled={busy()}
                    onClick={() => void run("plan", opt.num)}
                  >
                    {opt.label}
                  </button>
                )}
              </For>
            </div>
          </div>
        </Show>

        <Show when={loginState() === "pending_manual"}>
          <div class="row">
            <div class="row-l">
              <div>粘贴回调授权码</div>
              <div class="row-d">在授权页完成登录后，把页面给出的授权码或完整回调 URL 粘贴到这里。</div>
            </div>
            <div class="settings-actions">
              <input
                type="text"
                class="input-sm"
                placeholder="粘贴授权码或回调 URL"
                value={manualCode()}
                onInput={(e) => setManualCode(e.currentTarget.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") void run("submit");
                }}
              />
              <button type="button" class="btn-primary btn-sm" disabled={busy()} onClick={() => void run("submit")}>
                提交授权码
              </button>
            </div>
          </div>
        </Show>

        <Show when={showImport()}>
          <div class="row">
            <div class="row-l">
              <div>粘贴 CPA / AGY 凭证 JSON</div>
              <div class="row-d">
                支持 CPA 导出的 antigravity-*.json 或 AGY StoredToken JSON，提交后自动调用 agy 校验并落槽。
              </div>
              <textarea
                rows={4}
                placeholder='{"access_token":"...","refresh_token":"...","email":"...","expired":"..."}'
                value={importJson()}
                onInput={(e) => setImportJson(e.currentTarget.value)}
              />
            </div>
            <div class="settings-actions">
              <button
                type="button"
                class="btn-primary btn-sm"
                disabled={busy()}
                onClick={() => void run("import_paste")}
              >
                校验并导入
              </button>
            </div>
          </div>
        </Show>
      </Show>
    </section>
  );
}
