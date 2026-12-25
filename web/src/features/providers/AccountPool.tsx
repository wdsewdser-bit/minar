import { createEffect, createSignal, type JSX, on, Show } from "solid-js";
import { confirmDialog } from "../../components/ConfirmDialog.tsx";
import { KeyedFor } from "../../components/KeyedFor.tsx";
import { LoadError } from "../../components/LoadError.tsx";
import { SettingsCard, SettingsRow } from "../../components/SettingsCard.tsx";
import { count, t } from "../../i18n/translate.ts";
import { errorText } from "../../lib/errors.ts";
import type { FieldDrafts } from "../../lib/fieldDrafts.ts";
import { formatTime } from "../../lib/format/time.ts";
import { createPoll } from "../../lib/poll.ts";
import type { AccountMethod } from "../../rpc/methods.ts";

type Answer = Record<string, unknown>;
export type AccountAction = (method: AccountMethod, params?: Record<string, unknown>) => Promise<Answer>;

/** What the settings page hands to the card of a subscription channel. */
export interface AccountCardProps {
  action: AccountAction;
  /** Runs when an account was added, removed, switched or logged in again: other models may be on offer. */
  onChanged?: () => Promise<unknown>;
  canManage: boolean;
  saving: boolean;
  fields: FieldDrafts;
}

export interface PoolAccount {
  key: string;
  email: string | null;
  active: boolean;
  needs_login?: boolean;
  cooldown_until: number | null;
  cooldown_estimated: boolean;
}

/** The part of a status that all channels share. */
export interface PoolStatus<A extends PoolAccount> {
  accounts: A[];
  auto_rotate: boolean;
  /** "idle", "pending_...", "complete" or the reason why the login failed. */
  login_state: string;
}

const PENDING_POLL_MS = 2000;
const ACCOUNTS_POLL_MS = 15_000;

/** The login page of a channel. The server names it, but only the real issuer is ever opened. */
export function authorizationUrl(value: unknown, origin: string): string {
  const parsed = typeof value === "string" ? new URL(value) : undefined;
  if (parsed?.origin !== origin || parsed.username || parsed.password)
    throw new Error(t("The address for the login is not valid"));
  return parsed.href;
}

const isPending = (status: { login_state: string } | undefined) => Boolean(status?.login_state.startsWith("pending_"));
const usable = (status: PoolStatus<PoolAccount>) =>
  JSON.stringify(status.accounts.map(({ key, active, needs_login }) => [key, active, needs_login]));

/**
 * The accounts of one subscription channel, kept up to date while the card is on the page. The list comes only from
 * the status: the actions answer differently from channel to channel.
 */
export function createAccountPool<S extends PoolStatus<PoolAccount>>(
  channel: "agy" | "chatgpt",
  props: AccountCardProps,
) {
  const [status, setStatus] = createSignal<S>();
  const [loadError, setLoadError] = createSignal("");
  const [notice, setNotice] = createSignal("");
  const [error, setError] = createSignal("");
  const [running, setRunning] = createSignal(false);

  const call = (method: string, params?: Record<string, unknown>) =>
    props.action(`${channel}.${method}` as AccountMethod, params);
  const poll = createPoll({
    load: () => call("status"),
    apply: (answer) => {
      const before = status();
      const value = {
        ...answer,
        accounts: answer.accounts ?? [],
        auto_rotate: answer.auto_rotate !== false,
        login_state: answer.login_state ?? "idle",
      } as unknown as S;
      setStatus(() => value);
      setLoadError("");
      if (before && before.login_state !== value.login_state) setNotice("");
      if (before && usable(before) !== usable(value)) void props.onChanged?.();
      if (isPending(value)) return PENDING_POLL_MS;
      return value.accounts.length ? ACCOUNTS_POLL_MS : null;
    },
    failed: (reason) => setLoadError(errorText(reason)),
  });

  createEffect(
    on(
      () => [props.canManage, props.saving],
      ([canManage, saving]) => {
        poll.stop();
        if (canManage && !saving) void poll.refresh();
      },
    ),
  );

  /** Runs an action, then shows the new status and the text that the action returned, or why it failed. */
  const run = async (action: (request: typeof call) => Promise<string | void>, options: { login?: boolean } = {}) => {
    if (busy()) return;
    setRunning(true);
    setNotice("");
    setError("");
    poll.stop();
    try {
      const done = await action(call);
      await poll.refresh(options.login ? PENDING_POLL_MS : undefined);
      setNotice(done ?? "");
    } catch (reason) {
      setError(errorText(reason));
      poll.resume();
    } finally {
      setRunning(false);
    }
  };

  const busy = () => running() || props.saving;
  return {
    channel,
    status,
    loadError,
    notice,
    error,
    busy,
    pending: () => isPending(status()),
    refresh: () => poll.refresh(),
    run,
  };
}

/** The list of a channel's accounts. What is special about the channel comes from its card. */
export function AccountPool<A extends PoolAccount>(props: {
  title: string;
  sub: JSX.Element;
  "aria-label": string;
  /** The channel in a sentence, for example "AGY". */
  name: string;
  pool: ReturnType<typeof createAccountPool<PoolStatus<A>>>;
  card: AccountCardProps;
  /** What the login state means. */
  state: string;
  rotation: string;
  nameOf: (account: A) => string | null;
  details: (account: () => A) => JSX.Element;
  /** Settings of the channel, next to the rotation. */
  settings?: JSX.Element;
  /** The ways to add an account. */
  children: JSX.Element;
}) {
  const { pool } = props;
  const rotationKey = `${pool.channel}.auto_rotate`;
  const editRotation = (saved: boolean, enabled: boolean) => {
    // The save can run after the card has left the page: a disposed <Show> no longer gives out the action.
    const { action } = props.card;
    props.card.fields.edit(rotationKey, t("Automatic rotation of {name}", { name: props.name }), saved, enabled, () =>
      action(`${pool.channel}.set_auto_rotate`, { enabled }),
    );
  };
  const remove = async (account: A, name: string) => {
    const confirmed = await confirmDialog({
      title: t("Delete the {provider} account {name}?", { provider: props.name, name }),
      confirm: t("Delete"),
    });
    if (confirmed) await pool.run(async (call) => void (await call("delete", { key: account.key })));
  };
  return (
    <SettingsCard title={props.title} sub={props.sub} aria-label={props["aria-label"]}>
      <Show
        when={props.card.canManage}
        fallback={
          <p class="muted">{t("This device needs the right to manage before it can log in or manage accounts.")}</p>
        }
      >
        <Show
          when={pool.loadError()}
          fallback={pool.status() ? undefined : <p class="muted">{t("Reading the accounts…")}</p>}
        >
          {(reason) => (
            <LoadError
              message={t("The {provider} accounts could not be read: {error}", {
                provider: props.name,
                error: reason(),
              })}
              onRetry={() => void pool.refresh()}
            />
          )}
        </Show>
        <Show when={pool.status()}>
          {(status) => (
            <div class="settings-card-body">
              <SettingsRow
                title={count(
                  status().accounts.length,
                  "{n} {provider} account is set up",
                  "{n} {provider} accounts are set up",
                  { provider: props.name },
                )}
                desc={<span role="status">{pool.notice() || props.state}</span>}
                note={
                  <Show when={pool.error()}>
                    <p class="inline-alert" role="alert">
                      {pool.error()}
                    </p>
                  </Show>
                }
              >
                <button
                  type="button"
                  class="btn-ghost btn-sm"
                  disabled={pool.busy()}
                  onClick={() => void pool.refresh()}
                >
                  {t("Refresh")}
                </button>
              </SettingsRow>
              <SettingsRow
                title={t("Rotate the accounts automatically")}
                desc={props.rotation}
                field={(id) => (
                  <input
                    id={id}
                    type="checkbox"
                    checked={props.card.fields.read(rotationKey, status().auto_rotate)}
                    disabled={pool.busy()}
                    onChange={(event) => editRotation(status().auto_rotate, event.currentTarget.checked)}
                  />
                )}
              />
              {props.settings}
              <KeyedFor each={status().accounts} by={(account) => account.key}>
                {(account) => {
                  const name = () =>
                    props.nameOf(account()) ||
                    t("Account {n}", { n: status().accounts.findIndex(({ key }) => key === account().key) + 1 });
                  const settled = () => account().active && !account().cooldown_until && !account().needs_login;
                  return (
                    <SettingsRow
                      title={
                        <>
                          {name()}
                          {account().active ? t(" · in use") : ""}
                        </>
                      }
                      note={
                        <>
                          {props.details(account)}
                          <Show when={account().needs_login}>
                            <div class="row-d">
                              {t("This account needs a new login. Until then the rotation leaves it out.")}
                            </div>
                          </Show>
                          <Show when={account().cooldown_until}>
                            {(until) => (
                              <div class="row-d">
                                {t("Paused until {time}", { time: formatTime(until()) })}
                                {account().cooldown_estimated ? t(" (local estimate)") : ""}
                              </div>
                            )}
                          </Show>
                        </>
                      }
                    >
                      <div class="settings-actions">
                        <button
                          type="button"
                          class="btn-secondary btn-sm"
                          disabled={pool.busy() || settled()}
                          onClick={() =>
                            void pool.run(async (call) => void (await call("switch", { key: account().key })))
                          }
                        >
                          {t("Use this account")}
                        </button>
                        <button
                          type="button"
                          class="btn-ghost btn-sm"
                          disabled={pool.busy()}
                          onClick={() => void remove(account(), name())}
                        >
                          {t("Delete")}
                        </button>
                      </div>
                    </SettingsRow>
                  );
                }}
              </KeyedFor>
              {props.children}
            </div>
          )}
        </Show>
      </Show>
    </SettingsCard>
  );
}
