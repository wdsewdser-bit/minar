import { For, Show } from "solid-js";
import { CommitInput } from "../../components/CommitInput.tsx";
import { KeyedFor } from "../../components/KeyedFor.tsx";
import { Toggle } from "../../components/Toggle.tsx";
import { t } from "../../i18n/translate.ts";
import { formatTokens } from "../../lib/format/tokens.ts";
import type { ModelPoolItem } from "../../types.ts";
import { formatDurationInput } from "../usage/cacheKeepalive.ts";
import { type ModelPoolState, type PoolLimit, poolLabel } from "./createModelPool.ts";
import { type KeepaliveField, type KeepaliveTarget, overrideOf, overridePlaceholder } from "./keepaliveOverrides.ts";
import { outputSourceLabel } from "./outputLimit.ts";

/** One provider: its own limits, and a row for each of its models. */
export function ModelPoolGroup(props: { pool: ModelPoolState; provider: string; models: ModelPoolItem[] }) {
  const { pool } = props;
  const defaultTtl = () =>
    props.models.find((model) => model.default_cache_ttl_secs != null)?.default_cache_ttl_secs ??
    (/^(claude|chatgpt|codex)/.test(props.provider) ? 3600 : 300);
  return (
    <>
      <div class="select-group">
        <span>{props.provider}</span>
        <span class="muted">
          {props.models.filter(pool.isEnabled).length}/{props.models.length}
        </span>
        <span class="spacer" />
        <LimitInput limit={pool.providerWindow(props.provider)} disabled={pool.saving()} />
        <KeepaliveInputs pool={pool} target={{ provider: props.provider, defaultTtl: defaultTtl() }} />
        <button
          type="button"
          class="btn-link"
          disabled={pool.saving()}
          onClick={() => pool.enableAll(props.provider, true)}
        >
          {t("All on")}
        </button>
        <button
          type="button"
          class="btn-link"
          disabled={pool.saving()}
          onClick={() => pool.enableAll(props.provider, false)}
        >
          {t("All off")}
        </button>
      </div>
      <KeyedFor each={props.models} by={(model) => model.model_id}>
        {(model) => <ModelRow pool={pool} model={model()} defaultTtl={defaultTtl()} />}
      </KeyedFor>
    </>
  );
}

function ModelRow(props: { pool: ModelPoolState; model: ModelPoolItem; defaultTtl: number }) {
  const { pool } = props;
  const enabled = () => pool.isEnabled(props.model);
  return (
    <div class={`pool-item${enabled() ? "" : " off"}`}>
      <span class="pool-name">
        <span class="truncate">{poolLabel(props.model)}</span>
        <Show when={pool.isBound(props.model)}>
          <span class="tag">{t("used by a tier")}</span>
        </Show>
        <Show when={props.model.supports_vision}>
          <span class="tag">{t("images")}</span>
        </Show>
      </span>
      <LimitInput limit={pool.modelWindow(props.model)} disabled={pool.saving()} />
      <Show when={pool.modelOutput(props.model)}>
        {(limit) => (
          <>
            <LimitInput limit={limit()} disabled={pool.saving()} />
            <span class="tag" data-testid="output-source">
              {t("output {limit} · {source}", {
                limit: formatTokens(props.model.max_output_tokens),
                source: outputSourceLabel(props.model.max_output_source),
              })}
            </span>
          </>
        )}
      </Show>
      <KeepaliveInputs
        pool={pool}
        target={{
          provider: props.model.provider_id,
          model: props.model.model_id,
          defaultTtl: props.model.default_cache_ttl_secs ?? props.defaultTtl,
        }}
      />
      <Toggle
        label={t("Switch on {model}", { model: props.model.model_id })}
        checked={enabled()}
        disabled={pool.saving() || (enabled() && pool.isBound(props.model))}
        onChange={(on) => pool.enable(props.model, on)}
      />
    </div>
  );
}

function LimitInput(props: { limit: PoolLimit | undefined; disabled: boolean }) {
  return (
    <Show when={props.limit}>
      {(limit) => (
        <CommitInput
          class="ctx-win-input"
          label={limit().label}
          title={limit().title}
          placeholder={limit().placeholder}
          value={limit().text()}
          disabled={props.disabled}
          onCommit={(text) => limit().commit(text)}
        />
      )}
    </Show>
  );
}

const KEEPALIVE_INPUTS: ReadonlyArray<{
  field: KeepaliveField;
  name: string;
  hint: Record<"provider" | "model", string>;
}> = [
  {
    field: "ttl",
    name: t("Cache lifetime"),
    hint: {
      provider: t("Cache lifetime of the provider: 5m, 1h or seconds, 0 = off, empty = the default"),
      model: t("Cache lifetime of the model: 5m, 1h or seconds, 0 = off, empty = as the provider or the default"),
    },
  },
  {
    field: "interval",
    name: t("Keep-warm interval"),
    hint: {
      provider: t(
        "Keep-warm interval of the provider: at least 30 s and shorter than the cache lifetime, empty = the global one or automatic",
      ),
      model: t(
        "Keep-warm interval of the model: at least 30 s and shorter than the cache lifetime, empty = as the provider, the global one or automatic",
      ),
    },
  },
  {
    field: "count",
    name: t("Keep-warm requests"),
    hint: {
      provider: t("Most keep-warm requests of the provider, 0 to 10000, empty = the global limit"),
      model: t("Most keep-warm requests of the model, 0 to 10000, empty = as the provider or the global limit"),
    },
  },
];

function KeepaliveInputs(props: { pool: ModelPoolState; target: KeepaliveTarget }) {
  return (
    <Show when={props.pool.keepalive()}>
      {(config) => {
        const value = (field: KeepaliveField) => {
          const set = overrideOf(config(), field, props.target);
          return field === "count" ? (set ?? "") : formatDurationInput(set);
        };
        return (
          <span class="pool-ka-group">
            <For each={KEEPALIVE_INPUTS}>
              {({ field, name, hint }) => (
                <CommitInput
                  class="pool-ka-input"
                  label={`${props.target.model ?? props.target.provider} ${name}`}
                  title={hint[props.target.model === undefined ? "provider" : "model"]}
                  placeholder={overridePlaceholder(config(), field, props.target)}
                  value={value(field)}
                  disabled={props.pool.saving()}
                  onCommit={(text) => props.pool.editKeepalive(field, props.target, text)}
                />
              )}
            </For>
          </span>
        );
      }}
    </Show>
  );
}
