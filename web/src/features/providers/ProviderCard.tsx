import { type JSX, Show } from "solid-js";
import { RawText } from "../../components/Fold.tsx";
import { Icon } from "../../components/Icon.tsx";
import { t } from "../../i18n/translate.ts";
import { providerReason } from "../../lib/text.ts";
import type { ProviderStatus } from "../../rpc/wire.ts";
import { ProviderFacts } from "./ProviderFacts.tsx";
import { providerAvailability, unavailableProviderLabel } from "./providerStatus.ts";

/** One provider: whether it works, what can be done with it, its facts and the errors of the last check. */
export function ProviderCard(props: {
  provider: ProviderStatus;
  /** This provider is being checked now. */
  checking: boolean;
  /** Some provider is being checked: only one check runs at a time. */
  checkBusy: boolean;
  editing: boolean;
  onRecheck: () => void;
  /** Missing where the provider cannot be edited here, or not by this device. */
  onEdit?: () => void;
  onDelete?: () => void;
  /** The form, built while the provider is edited. */
  children: JSX.Element;
}) {
  const state = () =>
    props.provider.conversation_status === "ready"
      ? ["ok", t("Ready to use")]
      : props.provider.available
        ? ["ac", t("Reachable, a reply is not confirmed yet")]
        : [
            providerAvailability(props.provider) === "unavailable" ? "warn" : "ac",
            unavailableProviderLabel(props.provider),
          ];
  return (
    <article class={`card provider-card${props.editing ? " editing" : ""}`}>
      <div class="provider-head">
        <div class="provider-name">
          <strong>{props.provider.provider_id}</strong>
          <span class={`tag ${state()[0]}`}>{state()[1]}</span>
        </div>
        <div class="provider-ops">
          <button
            type="button"
            class="btn-secondary btn-sm"
            disabled={props.checkBusy}
            onClick={() => props.onRecheck()}
          >
            <Icon name="refresh" size={14} />
            {props.checking ? t("Checking…") : t("Check again")}
          </button>
          <Show when={props.onEdit}>
            <button
              type="button"
              class="btn-ghost btn-sm"
              aria-expanded={props.editing}
              onClick={() => props.onEdit?.()}
            >
              <Icon name="edit" size={14} />
              {props.editing ? t("Hide") : t("Edit")}
            </button>
          </Show>
          <Show when={props.onDelete}>
            <button type="button" class="btn-ghost btn-sm danger-text" onClick={() => props.onDelete?.()}>
              <Icon name="trash" size={14} />
              {t("Delete")}
            </button>
          </Show>
        </div>
      </div>
      <p class="provider-reason" title={props.provider.reason}>
        {providerReason(props.provider.reason, props.provider.available)}
      </p>
      <Show when={props.editing}>{props.children}</Show>
      <ProviderFacts provider={props.provider} />
      <Show when={props.provider.last_error}>{(text) => <RawText label={t("Why no reply came")} text={text()} />}</Show>
      <Show when={props.provider.models_error}>
        {(text) => <RawText label={t("Details of fetching the models")} text={text()} />}
      </Show>
    </article>
  );
}
