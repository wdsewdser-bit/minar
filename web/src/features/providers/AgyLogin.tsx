import { createSignal, For, Show } from "solid-js";
import { SettingsRow } from "../../components/SettingsCard.tsx";
import { serverText } from "../../i18n/serverText.ts";
import { rich, t } from "../../i18n/translate.ts";
import {
  type AccountCardProps,
  AccountPool,
  authorizationUrl,
  createAccountPool,
  type PoolAccount,
  type PoolStatus,
} from "./AccountPool.tsx";
import { type AgyImport, createAgyImport } from "./createAgyImport.ts";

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
  pending_browser: t("The AGY login is open in the browser. Finish it on the Google page."),
  pending_manual: t(
    "Open the Google page below and log in, then paste the code it gives you into the field and submit it.",
  ),
  pending_plan: t("This Google account has several AGY plans. Choose the one to use below."),
  complete: t("The AGY account was added, in a folder of its own."),
};

export function AgyLogin(props: AccountCardProps) {
  const pool = createAccountPool<AgyStatus>("agy", props);
  const credentials = createAgyImport(pool);

  const loginState = () => pool.status()?.login_state ?? "idle";
  const state = () => {
    if (loginState() !== "idle")
      return (
        LOGIN_STATE[loginState()] ?? (serverText(loginState()).replace(/^failed:\s*/, "") || t("The AGY login failed"))
      );
    return pool.status()?.accounts.length
      ? ""
      : t(
          "The login of the agy program on this computer is in use. To rotate between accounts, log in to more of them with the button below, one after another.",
        );
  };
  /** Named plans, or numbers when the CLI only said how many there are. */
  const plans = () => {
    const status = pool.status();
    if (status?.plan_options?.length) return status.plan_options;
    return Array.from({ length: Math.max(status?.plan_max ?? 0, 1) }, (_, index) => t("Plan {n}", { n: index + 1 }));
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
      return t("The AGY login was cancelled.");
    });

  return (
    <AccountPool
      title={t("AGY account pool (agy_gateway)")}
      sub={t(
        "Each account has its own folder in ~/.harness/agy-accounts/. Switching accounts does not touch the login of agy itself. Without any account here, the login of agy is used.",
      )}
      aria-label={t("AGY account pool")}
      name="AGY"
      pool={pool}
      card={props}
      state={state()}
      rotation={t(
        "When an account reaches its limit (429) or its login ends (401), it is paused and the next one goes on. Conversations stay as they are.",
      )}
      nameOf={(account) => account.email}
      details={(account) => (
        <>
          <div class="row-d mono">{t("Slot: {slot}", { slot: account().slot })}</div>
          <Show when={account().last_error}>
            <div class="row-d">{rich("Last error: {error}", { error: serverText(account().last_error!) })}</div>
          </Show>
        </>
      )}
    >
      <AddAccount
        status={pool.status()}
        busy={pool.busy()}
        credentials={credentials}
        onAdd={(method) => void add(method)}
        onCancel={pool.pending() ? () => void cancel() : undefined}
      />
      <Show when={loginState() === "pending_plan"}>
        <SettingsRow title={t("Choose an AGY plan")} desc={t("Choose the AGY plan of this Google account:")}>
          <div class="settings-actions">
            <For each={plans()}>
              {(plan, index) => (
                <button
                  type="button"
                  class="btn-primary btn-sm"
                  disabled={pool.busy()}
                  onClick={() => void submit(String(index() + 1), t("Plan chosen, finishing the login…"))}
                >
                  {plan}
                </button>
              )}
            </For>
          </div>
        </SettingsRow>
      </Show>
      <Show when={loginState() === "pending_manual"}>
        <LoginCode
          busy={pool.busy()}
          onSubmit={(code) => void submit(code, t("Code submitted, waiting until AGY has saved the login…"))}
        />
      </Show>
      <Show when={credentials.pasting()}>
        <PastedCredentials busy={pool.busy()} credentials={credentials} />
      </Show>
    </AccountPool>
  );
}

/** The ways to add an account, and the login page while a login waits for it. */
function AddAccount(props: {
  status: AgyStatus | undefined;
  busy: boolean;
  credentials: AgyImport;
  onAdd: (method: "browser" | "manual") => void;
  /** Set while a login is pending. */
  onCancel?: () => void;
}) {
  let fileInput: HTMLInputElement | undefined;
  const loginPage = () => {
    try {
      return authorizationUrl(props.status?.authorization_url, "https://accounts.google.com");
    } catch {
      return "";
    }
  };
  const importFiles = (list: FileList | null) => {
    const files = [...(list ?? [])];
    // Without this, choosing the same file again would not be a change.
    if (fileInput) fileInput.value = "";
    if (files.length) void props.credentials.importFiles(files);
  };
  return (
    <SettingsRow
      title={t("Add an account or log in again")}
      desc={t(
        "Log in with the browser, paste a code, or import OAuth JSON files that CPA or AGY exported (several at once are fine). An account with the same e-mail address is replaced.",
      )}
      note={
        <Show when={loginPage()}>
          <p>
            <a href={loginPage()} target="_blank" rel="noopener noreferrer">
              {props.status?.browser_opened_by_cli
                ? t("Open the Google page (if the browser did not open it)")
                : t("Open the Google page")}
            </a>
          </p>
        </Show>
      }
    >
      <div class="settings-actions">
        <button type="button" class="btn-primary btn-sm" disabled={props.busy} onClick={() => props.onAdd("browser")}>
          {t("Add an account with the browser")}
        </button>
        <button type="button" class="btn-secondary btn-sm" disabled={props.busy} onClick={() => props.onAdd("manual")}>
          {t("Add an account with a code (remote)")}
        </button>
        <button type="button" class="btn-secondary btn-sm" disabled={props.busy} onClick={() => fileInput?.click()}>
          {t("Import CPA credentials (JSON)")}
        </button>
        <button
          type="button"
          class="btn-ghost btn-sm"
          aria-expanded={props.credentials.pasting()}
          disabled={props.busy}
          onClick={() => props.credentials.setPasting((open) => !open)}
        >
          {props.credentials.pasting() ? t("Hide the field") : t("Paste JSON")}
        </button>
        <input
          ref={fileInput}
          type="file"
          accept=".json,application/json"
          multiple
          hidden
          onChange={(event) => importFiles(event.currentTarget.files)}
        />
        <Show when={props.onCancel}>
          <button type="button" class="btn-ghost btn-sm" disabled={props.busy} onClick={() => props.onCancel?.()}>
            {t("Cancel the login")}
          </button>
        </Show>
      </div>
    </SettingsRow>
  );
}

/** The field for what the login page answered. It is empty again for the next login. */
function LoginCode(props: { busy: boolean; onSubmit: (code: string) => void }) {
  const [code, setCode] = createSignal("");
  return (
    <SettingsRow
      stack
      title={t("Paste the code of the login")}
      desc={t("After the login, paste the code from the page here, or the whole address it sent you to.")}
    >
      <form
        class="settings-entry"
        onSubmit={(event) => {
          event.preventDefault();
          if (code().trim()) props.onSubmit(code().trim());
        }}
      >
        <input
          aria-label={t("Code or callback URL")}
          placeholder={t("Paste the code or the callback URL")}
          autocomplete="off"
          value={code()}
          onInput={(event) => setCode(event.currentTarget.value)}
        />
        <button type="submit" class="btn-primary btn-sm" disabled={props.busy || !code().trim()}>
          {t("Submit the code")}
        </button>
      </form>
    </SettingsRow>
  );
}

function PastedCredentials(props: { busy: boolean; credentials: AgyImport }) {
  return (
    <SettingsRow
      stack
      title={t("Paste the CPA or AGY credentials as JSON")}
      desc={t(
        "An antigravity-*.json exported by CPA, or the StoredToken JSON of AGY. agy checks it, then it is saved as an account.",
      )}
    >
      <textarea
        class="code-input"
        aria-label={t("Credentials (JSON)")}
        rows={4}
        spellcheck={false}
        placeholder='{"access_token":"...","refresh_token":"...","email":"...","expired":"..."}'
        value={props.credentials.text()}
        onInput={(event) => props.credentials.setText(event.currentTarget.value)}
      />
      <div class="settings-actions">
        <button
          type="button"
          class="btn-primary btn-sm"
          disabled={props.busy || !props.credentials.text().trim()}
          onClick={() => void props.credentials.importText()}
        >
          {t("Check and import")}
        </button>
      </div>
    </SettingsRow>
  );
}
