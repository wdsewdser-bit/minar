import { type JSX, Show } from "solid-js";
import { RawText } from "../../components/Fold.tsx";
import { Icon } from "../../components/Icon.tsx";
import { zhReason } from "../../lib/text.ts";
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
      ? ["ok", "可对话"]
      : props.provider.available
        ? ["ac", "可连通 · 对话待验证"]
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
            {props.checking ? "检测中…" : "重新检测"}
          </button>
          <Show when={props.onEdit}>
            <button
              type="button"
              class="btn-ghost btn-sm"
              aria-expanded={props.editing}
              onClick={() => props.onEdit?.()}
            >
              <Icon name="edit" size={14} />
              {props.editing ? "收起" : "编辑"}
            </button>
          </Show>
          <Show when={props.onDelete}>
            <button type="button" class="btn-ghost btn-sm danger-text" onClick={() => props.onDelete?.()}>
              <Icon name="trash" size={14} />
              删除
            </button>
          </Show>
        </div>
      </div>
      <p class="provider-reason" title={props.provider.reason}>
        {zhReason(props.provider.reason, props.provider.available)}
      </p>
      <Show when={props.editing}>{props.children}</Show>
      <ProviderFacts provider={props.provider} />
      <Show when={props.provider.last_error}>{(text) => <RawText label="对话失败原因" text={text()} />}</Show>
      <Show when={props.provider.models_error}>{(text) => <RawText label="模型拉取详情" text={text()} />}</Show>
    </article>
  );
}
