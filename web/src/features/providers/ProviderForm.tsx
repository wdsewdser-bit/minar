import { createEffect, createSignal, For, onCleanup, Show } from "solid-js";
import { Select } from "../../components/Select.tsx";
import { serverText } from "../../i18n/serverText.ts";
import { t } from "../../i18n/translate.ts";
import { errorText } from "../../lib/errors.ts";
import {
  addCustomModel,
  KIND_OPTIONS,
  looksLikeKey,
  type ProviderDraft,
  validateProviderDraft,
  withPastedKey,
} from "./providerDraft.ts";

type EditDraft = (part: Partial<ProviderDraft>) => void;

/** Where the key comes from: typed here, or the name of an environment variable. */
function KeyFields(props: { draft: ProviderDraft; onEdit: EditDraft; onSwitch: EditDraft }) {
  return (
    <>
      <div class="field">
        <span>{t("Where the key comes from")}</span>
        <Select
          ariaLabel={t("Where the key comes from")}
          value={props.draft.keyMode ?? "env"}
          options={[
            { value: "direct", label: t("Type the key") },
            { value: "env", label: t("Name an environment variable") },
          ]}
          onChange={(v) => props.onSwitch({ keyMode: v === "direct" ? "direct" : "env", key: "" })}
        />
      </div>
      <Show
        when={props.draft.keyMode === "direct"}
        fallback={
          <>
            <label class="field">
              <span>{t("Environment variable with the key")}</span>
              <input
                aria-label={t("Environment variable with the key")}
                autocomplete="off"
                type={looksLikeKey(props.draft.keyEnv) ? "password" : "text"}
                placeholder="MY_API_KEY"
                value={props.draft.keyEnv}
                onInput={(e) => props.onEdit({ keyEnv: e.currentTarget.value })}
              />
            </label>
            <Show when={looksLikeKey(props.draft.keyEnv)}>
              <p class="inline-alert" role="status">
                {t("This looks like a key, not like the name of a variable. ")}
                <button
                  type="button"
                  class="btn-secondary btn-sm"
                  onClick={() => props.onSwitch(withPastedKey(props.draft))}
                >
                  {t("Use it as the key")}
                </button>
              </p>
            </Show>
          </>
        }
      >
        <label class="field">
          <span>{t("Key{keep}", { keep: props.draft.keepKey ? t(" (leave it empty to keep the old one)") : "" })}</span>
          <input
            aria-label={t("Key")}
            type="password"
            autocomplete="new-password"
            value={props.draft.key ?? ""}
            onInput={(e) => props.onEdit({ key: e.currentTarget.value })}
          />
        </label>
      </Show>
    </>
  );
}

/** Model ids typed by the user; they stand next to the ones the server fetched. */
function CustomModels(props: {
  models: string[];
  /** The id that is not added yet. The form owns it: it counts as an unsaved change. */
  typed: string;
  onType: (text: string) => void;
  onChange: (models: string[]) => void;
}) {
  const [error, setError] = createSignal("");
  const add = () => {
    const result = addCustomModel(props.models, props.typed);
    setError(result.error ?? "");
    if (result.error) return;
    props.onChange(result.list);
    props.onType("");
  };
  return (
    <fieldset class="field custom-models">
      <legend>{t("Add a model ID by hand")}</legend>
      <div class="row">
        <input
          aria-label={t("Model ID")}
          value={props.typed}
          placeholder={t("For example @preset/dsk or deepseek/deepseek-v4:floor")}
          onInput={(e) => {
            props.onType(e.currentTarget.value);
            setError("");
          }}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              add();
            }
          }}
        />
        <button type="button" class="btn-secondary btn-sm" onClick={add}>
          {t("Add")}
        </button>
      </div>
      <Show when={error()}>
        <p class="inline-alert" role="alert">
          {error()}
        </p>
      </Show>
      <ul class="ref-list">
        <For each={props.models}>
          {(m) => (
            <li>
              <code>{m}</code> <small class="menu-hint">{t("custom")}</small>
              <button
                type="button"
                class="btn-ghost btn-sm"
                aria-label={t("Delete the model {model}", { model: m })}
                onClick={() => props.onChange(props.models.filter((x) => x !== m))}
              >
                {t("Delete")}
              </button>
            </li>
          )}
        </For>
      </ul>
      <small class="muted">
        {t(
          "They stay next to the fetched models, also after a new check. They need not be in the /models list of the provider.",
        )}
      </small>
    </fieldset>
  );
}

/** JSON that goes into every request of this provider, or of one model. */
function RequestParameters(props: { draft: ProviderDraft; onEdit: EditDraft }) {
  return (
    <>
      <label class="field">
        <span>{t("Extra request parameters for all models (JSON)")}</span>
        <textarea
          aria-label={t("Extra request parameters for all models")}
          rows="4"
          spellcheck={false}
          placeholder={'{"provider":{"order":["fireworks"],"allow_fallbacks":false}}'}
          value={props.draft.extraBodyText ?? ""}
          onInput={(e) => props.onEdit({ extraBodyText: e.currentTarget.value })}
        />
      </label>
      <label class="field">
        <span>{t("Extra request parameters for single models (JSON, they win over the ones above)")}</span>
        <textarea
          aria-label={t("Extra request parameters for single models")}
          rows="4"
          spellcheck={false}
          placeholder={`{"${t("model ID")}":{"service_tier":"flex"}}`}
          value={props.draft.modelExtraText ?? ""}
          onInput={(e) => props.onEdit({ modelExtraText: e.currentTarget.value })}
        />
      </label>
      <small class="muted">
        {t(
          "They are merged into the request. model, messages, input, tools, stream, stream_options and tool_choice belong to Minar and cannot be changed. Do not enter a key here.",
        )}
      </small>
    </>
  );
}

/** The form of a native API provider. Saving also checks the provider. */
export function ProviderForm(props: {
  initial: ProviderDraft;
  idLocked?: boolean;
  onSave: (d: ProviderDraft) => Promise<string>;
  onCancel?: () => void;
  onDirtyChange?: (dirty: boolean) => void;
  submitLabel?: string;
}) {
  const [baseline, setBaseline] = createSignal<ProviderDraft>({ ...props.initial });
  const [d, setD] = createSignal<ProviderDraft>({ ...props.initial });
  const [busy, setBusy] = createSignal(false);
  const [newModel, setNewModel] = createSignal("");
  createEffect(() => {
    const dirty = JSON.stringify(d()) !== JSON.stringify(baseline()) || newModel().trim().length > 0;
    props.onDirtyChange?.(dirty);
  });
  onCleanup(() => props.onDirtyChange?.(false));
  const edit = (part: Partial<ProviderDraft>) => setD({ ...d(), ...part });
  const switchKey = (part: Partial<ProviderDraft>) => {
    edit(part);
    setMsg(null);
  };
  const [msg, setMsg] = createSignal<{ ok: boolean; text: string } | null>(null);
  const submit = async (e: Event) => {
    e.preventDefault();
    const invalid = validateProviderDraft(d());
    if (invalid) {
      setMsg({ ok: false, text: invalid });
      return;
    }
    setBusy(true);
    setMsg(null);
    try {
      const saved = d();
      const text = serverText(await props.onSave(saved));
      const clean = { ...saved, key: "", keepKey: saved.keyMode === "direct" };
      setBaseline(clean);
      // Keep what was typed while the request was on its way.
      setD((current) => (current === saved ? clean : current));
      setMsg({ ok: true, text });
    } catch (err) {
      setMsg({ ok: false, text: t("Saving failed: {error}", { error: errorText(err) }) });
    } finally {
      setBusy(false);
    }
  };
  return (
    <form class="provider-form" onSubmit={(e) => void submit(e)}>
      <label class="field">
        <span>{t("ID of the provider")}</span>
        <input
          aria-label={t("ID of the provider")}
          value={d().id}
          disabled={props.idLocked}
          placeholder={t("Letters, digits, _ or -")}
          onInput={(e) => edit({ id: e.currentTarget.value })}
        />
      </label>
      <label class="field">
        <span>{t("Address")}</span>
        <input
          aria-label={t("Address of the provider")}
          type="url"
          placeholder="https://api.example.com/v1"
          value={d().url}
          onInput={(e) => edit({ url: e.currentTarget.value })}
        />
      </label>
      <KeyFields draft={d()} onEdit={edit} onSwitch={switchKey} />
      <div class="field">
        <span>{t("Protocol")}</span>
        <Select ariaLabel={t("Protocol")} value={d().kind} options={KIND_OPTIONS} onChange={(kind) => edit({ kind })} />
      </div>
      <label class="field row">
        <input
          type="checkbox"
          aria-label={t("Fetch the list of models")}
          checked={d().discoverModels !== false}
          onChange={(e) => edit({ discoverModels: e.currentTarget.checked })}
        />
        <span>{t("Fetch the list of models")}</span>
        <small class="muted">
          {d().discoverModels === false
            ? t("Off: /models is not asked, fetched models are not shown, only the models added below are used.")
            : t("On: the models come from /models of the provider, next to the ones added by hand.")}
        </small>
      </label>
      <CustomModels
        models={d().customModels ?? []}
        typed={newModel()}
        onType={setNewModel}
        onChange={(customModels) => edit({ customModels })}
      />
      <RequestParameters draft={d()} onEdit={edit} />
      <Show when={msg()}>
        <p class={msg()!.ok ? "form-msg ok" : "inline-alert"} role="status">
          {msg()!.text}
        </p>
      </Show>
      <div class="form-actions">
        <Show when={props.onCancel}>
          <button type="button" class="btn-secondary btn-sm" disabled={busy()} onClick={props.onCancel}>
            {t("Cancel")}
          </button>
        </Show>
        <button type="submit" class="btn-primary btn-sm" disabled={busy()}>
          {busy() ? t("Saving and checking…") : (props.submitLabel ?? t("Save and check"))}
        </button>
      </div>
    </form>
  );
}
