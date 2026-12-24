import { createEffect, createSignal, on, Show } from "solid-js";
import { SettingsRow } from "../../components/SettingsCard.tsx";
import { formatTime } from "../../lib/format/time.ts";
import {
  type AccountCardProps,
  AccountPool,
  authorizationUrl,
  createAccountPool,
  type PoolAccount,
  type PoolStatus,
} from "./AccountPool.tsx";

interface ChatGptAccount extends PoolAccount {
  display_name: string | null;
  space_type: "personal" | "team" | "unknown";
  plan_type: string | null;
  workspace_name: string | null;
  using_credits?: boolean;
  quota: { windows: { limit_id: string; window_minutes: number; used_percent: number; reset_at_ms: number | null }[] };
}

interface ChatGptStatus extends PoolStatus<ChatGptAccount> {
  logged_in: boolean;
  fast_mode?: string;
}

function windowLabel(account: ChatGptAccount, minutes: 300 | 10080): string {
  const label = minutes === 300 ? "5 小时" : "周额度";
  const window = account.quota.windows.find((w) => w.limit_id === "codex" && w.window_minutes === minutes);
  if (!window) return `${label}：暂无数据`;
  const reset = window.reset_at_ms ? `（${formatTime(window.reset_at_ms)} 重置）` : "";
  return `${label}：剩余 ${Math.round(100 - window.used_percent)}%${reset}`;
}

const FAST_KEY = "chatgpt.fast_mode";
const LOGIN_STATE: Record<string, string> = {
  complete: "ChatGPT 已登录；模型从订阅端点获取。",
  pending_browser: "等待浏览器授权…",
  pending_device: "等待浏览器授权…",
};
const SPACE = { team: "Team", personal: "个人", unknown: "空间类型未知" };

export function ChatGptLogin(props: AccountCardProps) {
  const pool = createAccountPool<ChatGptStatus>("chatgpt", props);
  /** Only the answer to the login names the page and the code. */
  const [login, setLogin] = createSignal<{ url: string; code: string }>();
  createEffect(on(pool.status, () => !pool.pending() && setLogin(undefined)));

  const state = () => {
    const status = pool.status();
    if (!status || status.login_state === "idle") return status?.logged_in ? "ChatGPT 已登录" : "尚未登录";
    return LOGIN_STATE[status.login_state] ?? status.login_state;
  };
  const add = (method: "browser" | "device") =>
    pool.run(
      async (call) => {
        const answer = await call("add", { method });
        const url = authorizationUrl(answer.authorization_url ?? answer.verification_url, "https://auth.openai.com");
        setLogin({ url, code: String(answer.user_code ?? "") });
        window.open(url, "_blank", "noopener,noreferrer");
      },
      { login: true },
    );
  const fastMode = () => pool.status()?.fast_mode ?? "team_only";
  const editFast = (mode: string) => {
    const { action } = props;
    props.fields.edit(FAST_KEY, "ChatGPT Fast", fastMode(), mode, () => action("chatgpt.set_fast_mode", { mode }));
  };
  return (
    <AccountPool
      title="ChatGPT Plus / Pro"
      sub="直接使用本人的订阅，不经过 CLI 或 CPA。非公开接口可能失效；届时请手动改用 CPA 或 API key。"
      aria-label="ChatGPT 订阅登录"
      name="ChatGPT"
      pool={pool}
      card={props}
      state={state()}
      rotation="遇到 429 限额或登录失效时，自动切换到下一个可用账号。"
      nameOf={(account) => account.display_name || account.email}
      details={(account) => (
        <>
          <div class="row-d">
            {SPACE[account().space_type]}
            {account().workspace_name ? ` · ${account().workspace_name}` : ""}
          </div>
          <Show when={account().display_name && account().email}>
            <div class="row-d">{account().email}</div>
          </Show>
          <Show when={account().using_credits}>
            <div class="row-d">订阅额度已用尽，当前正在使用积分</div>
          </Show>
          <div class="row-d chatgpt-quota-windows">
            <span>{windowLabel(account(), 300)}</span>
            <span>{windowLabel(account(), 10080)}</span>
          </div>
        </>
      )}
      settings={
        <SettingsRow
          title="Fast"
          desc="Fast 约 1.5 倍速，约 2 倍消耗；Team 空间本月使用 Fast 不额外消耗额度，Plus 个人空间会额外消耗。"
          field={(id) => (
            <select
              id={id}
              value={props.fields.read(FAST_KEY, fastMode())}
              disabled={pool.busy()}
              onChange={(event) => editFast(event.currentTarget.value)}
            >
              <option value="off">关</option>
              <option value="team_only">仅 Team 号</option>
              <option value="all">所有号</option>
            </select>
          )}
        />
      }
    >
      <SettingsRow
        title="订阅登录"
        desc="本机使用浏览器登录；远程终端使用设备码。导入只读 ~/.codex/auth.json，与 Codex 共用刷新令牌可能冲突，建议独立登录。"
        note={
          <Show when={login()}>
            {(open) => (
              <>
                <p>
                  <a href={open().url} target="_blank" rel="noopener noreferrer">
                    打开授权页（弹窗被拦截时点此）
                  </a>
                </p>
                <Show when={open().code}>
                  <p>
                    设备码：<strong class="mono">{open().code}</strong>
                  </p>
                </Show>
              </>
            )}
          </Show>
        }
      >
        <div class="settings-actions">
          <button type="button" class="btn-primary btn-sm" disabled={pool.busy()} onClick={() => void add("browser")}>
            用浏览器添加账号
          </button>
          <button type="button" class="btn-secondary btn-sm" disabled={pool.busy()} onClick={() => void add("device")}>
            用设备码添加账号
          </button>
          <button
            type="button"
            class="btn-secondary btn-sm"
            disabled={pool.busy()}
            onClick={() => void pool.run(async (call) => void (await call("import")))}
          >
            从 Codex 导入
          </button>
        </div>
      </SettingsRow>
    </AccountPool>
  );
}
