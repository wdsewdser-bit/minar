import { createEffect, createSignal, on, Show } from "solid-js";
import { SettingsRow } from "../../components/SettingsCard.tsx";
import { serverText } from "../../i18n/serverText.ts";
import { rich, t } from "../../i18n/translate.ts";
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
  const label = minutes === 300 ? t("5 hours") : t("Weekly quota");
  const window = account.quota.windows.find((w) => w.limit_id === "codex" && w.window_minutes === minutes);
  if (!window) return t("{label}: no data yet", { label });
  const reset = window.reset_at_ms ? t(" (resets {time})", { time: formatTime(window.reset_at_ms) }) : "";
  return t("{label}: {percent}% left{reset}", { label, percent: Math.round(100 - window.used_percent), reset });
}

const FAST_KEY = "chatgpt.fast_mode";
const LOGIN_STATE: Record<string, string> = {
  complete: t("Logged in to ChatGPT. The models come from the subscription."),
  pending_browser: t("Waiting for the login in the browser…"),
  pending_device: t("Waiting for the login in the browser…"),
};
const SPACE = { team: "Team", personal: t("Personal"), unknown: t("Kind of workspace unknown") };

export function ChatGptLogin(props: AccountCardProps) {
  const pool = createAccountPool<ChatGptStatus>("chatgpt", props);
  /** Only the answer to the login names the page and the code. */
  const [login, setLogin] = createSignal<{ url: string; code: string }>();
  createEffect(on(pool.status, () => !pool.pending() && setLogin(undefined)));

  const state = () => {
    const status = pool.status();
    if (!status || status.login_state === "idle")
      return status?.logged_in ? t("Logged in to ChatGPT") : t("Not logged in yet");
    return LOGIN_STATE[status.login_state] ?? serverText(status.login_state);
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
      sub={t(
        "Uses your own subscription directly, without a CLI or CPA. The interface is not public and can stop working. Then switch to CPA or an API key yourself.",
      )}
      aria-label={t("ChatGPT subscription login")}
      name="ChatGPT"
      pool={pool}
      card={props}
      state={state()}
      rotation={t("When an account reaches its limit (429) or its login ends, the next one goes on.")}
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
            <div class="row-d">{t("The quota of the subscription is used up, credits are being used now")}</div>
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
          desc={t(
            "Fast is about 1.5 times as fast and uses about twice the quota. This month Team workspaces use no extra quota for it, personal Plus accounts do.",
          )}
          field={(id) => (
            <select
              id={id}
              value={props.fields.read(FAST_KEY, fastMode())}
              disabled={pool.busy()}
              onChange={(event) => editFast(event.currentTarget.value)}
            >
              <option value="off">{t("Never")}</option>
              <option value="team_only">{t("Team accounts only")}</option>
              <option value="all">{t("All accounts")}</option>
            </select>
          )}
        />
      }
    >
      <SettingsRow
        title={t("Log in to the subscription")}
        desc={t(
          "Use the browser on this computer, or a device code on a remote terminal. The import only reads ~/.codex/auth.json. Sharing its refresh token with Codex can cause conflicts, so a login of its own is better.",
        )}
        note={
          <Show when={login()}>
            {(open) => (
              <>
                <p>
                  <a href={open().url} target="_blank" rel="noopener noreferrer">
                    {t("Open the login page (if the browser blocked it)")}
                  </a>
                </p>
                <Show when={open().code}>
                  <p>{rich("Device code: {code}", { code: <strong class="mono">{open().code}</strong> })}</p>
                </Show>
              </>
            )}
          </Show>
        }
      >
        <div class="settings-actions">
          <button type="button" class="btn-primary btn-sm" disabled={pool.busy()} onClick={() => void add("browser")}>
            {t("Add an account with the browser")}
          </button>
          <button type="button" class="btn-secondary btn-sm" disabled={pool.busy()} onClick={() => void add("device")}>
            {t("Add an account with a device code")}
          </button>
          <button
            type="button"
            class="btn-secondary btn-sm"
            disabled={pool.busy()}
            onClick={() => void pool.run(async (call) => void (await call("import")))}
          >
            {t("Import from Codex")}
          </button>
        </div>
      </SettingsRow>
    </AccountPool>
  );
}
