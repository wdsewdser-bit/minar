import { batch, createSignal, For, Show } from "solid-js";
import { Dialog } from "../../components/Dialog.tsx";
import { t } from "../../i18n/translate.ts";
import type { ProviderDeleteResult } from "../../types.ts";
import { providerDeleteError } from "./providerStatus.ts";

type Reference = ProviderDeleteResult["references"][number];

const referenceText = (r: Reference) =>
  r.kind === "tier"
    ? t("Tier {tier} ({scope}){main}{second}", {
        tier: r.tier ?? "?",
        scope: r.scope === "project" ? t("project") : t("this computer"),
        main: r.primary ? t(", main model") : "",
        second: r.fallback ? t(", second model") : "",
      })
    : t("Session “{title}”", { title: r.title || r.session_id || "?" });

function References(props: { items: Reference[] }) {
  return (
    <ul class="ref-list">
      <For each={props.items}>{(r) => <li>{referenceText(r)}</li>}</For>
    </ul>
  );
}

/**
 * Asks before a provider is deleted. When tiers or sessions still use it, the server deletes nothing and
 * names them; a second yes deletes it anyway.
 */
export function ProviderDeletion(props: {
  id: string;
  onDelete: (id: string, force: boolean) => Promise<ProviderDeleteResult>;
  onClose: () => void;
}) {
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal("");
  const [deleted, setDeleted] = createSignal(false);
  /** Missing until the server has looked for them. */
  const [references, setReferences] = createSignal<Reference[]>();
  const confirm = async () => {
    setBusy(true);
    setError("");
    try {
      const result = await props.onDelete(props.id, references() !== undefined);
      batch(() => {
        setDeleted(result.deleted);
        setReferences(result.references ?? []);
      });
    } catch (e) {
      setError(providerDeleteError(e));
    }
    setBusy(false);
  };
  return (
    <Dialog
      title={deleted() ? t("Provider deleted") : t("Delete the provider “{id}”?", { id: props.id })}
      busy={busy()}
      onClose={props.onClose}
      footer={
        <Show
          when={!deleted()}
          fallback={
            <button type="button" class="btn-primary" onClick={props.onClose}>
              {t("OK")}
            </button>
          }
        >
          <button type="button" class="btn-secondary" disabled={busy()} onClick={props.onClose}>
            {t("Cancel")}
          </button>
          <button type="button" class="btn-danger" disabled={busy()} onClick={() => void confirm()}>
            {busy() ? t("One moment…") : references() ? t("Delete anyway") : t("Delete it")}
          </button>
        </Show>
      }
    >
      <Show when={error()}>
        <p class="inline-alert" role="alert">
          {error()}
        </p>
      </Show>
      <Show
        when={deleted()}
        fallback={
          <>
            <p>
              {t(
                "This removes the settings of the provider and the key saved on this computer. The account at the provider is not touched.",
              )}
            </p>
            <Show when={!references()}>
              <p class="muted">{t("Before that, it is checked whether a tier or a session uses it.")}</p>
            </Show>
            <Show when={references()?.length}>
              <p>
                {t(
                  "These tiers and sessions still use it. Afterwards they show “no longer available” and need another model before anything can be sent. No other provider takes over by itself:",
                )}
              </p>
              <References items={references()!} />
            </Show>
          </>
        }
      >
        <p>{t("“{id}” was deleted.", { id: props.id })}</p>
        <Show when={references()?.length}>
          <p class="inline-alert">
            {t(
              "These tiers or sessions still point to it and are marked “no longer available”. Choose another model in “Models and tiers” or in the session:",
            )}
          </p>
          <References items={references()!} />
        </Show>
      </Show>
    </Dialog>
  );
}
