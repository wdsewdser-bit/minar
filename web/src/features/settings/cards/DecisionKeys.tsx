import { createSignal, For, Show } from "solid-js";
import { confirmDialog } from "../../../components/ConfirmDialog.tsx";
import { Icon } from "../../../components/Icon.tsx";
import { SettingsRow } from "../../../components/SettingsCard.tsx";
import { serverText } from "../../../i18n/serverText.ts";
import { t } from "../../../i18n/translate.ts";
import { errorText } from "../../../lib/errors.ts";
import { formatTime } from "../../../lib/format/time.ts";
import type { DecisionSettings } from "../../../rpc/wire.ts";
import type { DecisionDraft } from "../drafts/createDecisionDraft.ts";

/** The keys of the decision service. Only the last characters of a saved key are shown. */
export function DecisionKeys(props: { decision: DecisionDraft; settings: DecisionSettings }) {
  const { edit, newKeys, setNewKeys, canDeleteKeys, deleteKey } = props.decision;
  const [deleting, setDeleting] = createSignal("");
  const [error, setError] = createSignal("");
  const remove = async (keyId: string, label: string) => {
    const yes = await confirmDialog({
      title: t("Delete {label}?", { label }),
      text: t(
        "A saved key is removed from the encrypted storage of this computer. For an environment variable, the variable of the user is deleted if possible. The key stays valid at the provider.",
      ),
      confirm: t("Delete"),
    });
    if (!yes) return;
    setDeleting(keyId);
    setError("");
    try {
      await deleteKey(keyId);
    } catch (reason) {
      setError(t("Not deleted: {error}", { error: errorText(reason) }));
    } finally {
      setDeleting("");
    }
  };
  const DeleteButton = (button: { keyId: string; label: string; ariaLabel: string }) => (
    <Show when={canDeleteKeys()}>
      <button
        type="button"
        class="btn-ghost btn-sm danger-text"
        disabled={deleting() === button.keyId}
        aria-label={button.ariaLabel}
        onClick={() => void remove(button.keyId, button.label)}
      >
        <Icon name="trash" size={14} />
        {deleting() === button.keyId ? t("Deleting…") : t("Delete")}
      </button>
    </Show>
  );
  return (
    <>
      <h3 class="group-h">{t("Keys of the decision API")}</h3>
      <div class="settings-group">
        <SettingsRow title={t("State of the keys")} desc={t("Keys are never shown")}>
          <span class={props.settings.configured ? "tag ok" : "tag warn"}>
            {props.settings.configured ? t("Set up") : t("Not set up")}
          </span>
        </SettingsRow>
        <SettingsRow
          title={t("Name of the environment variable")}
          desc={t(
            "Reads the Windows user variables GEMINI_API_KEY, GEMINI_API_KEY_2 and so on, and skips empty ones. The daily limits start again at midnight Pacific time.",
          )}
        >
          <input
            aria-label={t("Environment variable of the decision key")}
            value={props.settings.api_key_env}
            placeholder="GEMINI_API_KEY"
            onInput={(e) => edit({ api_key_env: e.currentTarget.value })}
          />
        </SettingsRow>
        <SettingsRow
          title={t("Or add several new keys")}
          desc={t("One per line. They are saved encrypted and never shown again.")}
          stack
        >
          <textarea
            aria-label={t("New keys for the decision API")}
            class="secret"
            autocomplete="off"
            spellcheck={false}
            value={newKeys()}
            onInput={(e) => setNewKeys(e.currentTarget.value)}
          />
        </SettingsRow>
        <Show when={error()}>
          <p class="inline-alert" role="alert">
            {error()}
          </p>
        </Show>
        <For each={props.settings.saved_keys ?? []}>
          {(key) => (
            <SettingsRow title={t("Saved keys")} desc={<>…{key.suffix}</>} mono>
              <span class="muted">
                {props.settings.keys?.find((known) => known.suffix === key.suffix)?.status ?? ""}
              </span>
              <DeleteButton
                keyId={key.key_id}
                label={t("Key …{end}", { end: key.suffix })}
                ariaLabel={t("Delete the key …{end}", { end: key.suffix })}
              />
            </SettingsRow>
          )}
        </For>
        <For each={props.settings.environment_keys ?? []}>
          {(key) => (
            <SettingsRow title={t("Environment variables")} desc={key.name} mono>
              <DeleteButton
                keyId={key.key_id}
                label={t("Environment variable {name}", { name: key.name })}
                ariaLabel={t("Delete the use of the environment variable {name}", { name: key.name })}
              />
            </SettingsRow>
          )}
        </For>
        {/* A server that does not say where its keys come from. */}
        <Show when={!props.settings.saved_keys && !props.settings.environment_keys}>
          <For each={props.settings.keys ?? []}>
            {(key) => (
              <SettingsRow title={<>Key {key.index}</>} desc={<>…{key.suffix}</>} mono>
                <span class="muted">
                  {serverText(key.status)}
                  <Show when={key.cooldown_until_ms > Date.now()}>
                    {t(" · paused until {time}", { time: formatTime(key.cooldown_until_ms) })}
                  </Show>
                </span>
              </SettingsRow>
            )}
          </For>
        </Show>
      </div>
    </>
  );
}
