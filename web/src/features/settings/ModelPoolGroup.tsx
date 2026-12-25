import { For, Show } from "solid-js";
import { CommitInput } from "../../components/CommitInput.tsx";
import { KeyedFor } from "../../components/KeyedFor.tsx";
import { Toggle } from "../../components/Toggle.tsx";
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
          全开
        </button>
        <button
          type="button"
          class="btn-link"
          disabled={pool.saving()}
          onClick={() => pool.enableAll(props.provider, false)}
        >
          全关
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
          <span class="tag">档位使用中</span>
        </Show>
        <Show when={props.model.supports_vision}>
          <span class="tag">图片</span>
        </Show>
      </span>
      <LimitInput limit={pool.modelWindow(props.model)} disabled={pool.saving()} />
      <Show when={pool.modelOutput(props.model)}>
        {(limit) => (
          <>
            <LimitInput limit={limit()} disabled={pool.saving()} />
            <span class="tag" data-testid="output-source">
              输出 {formatTokens(props.model.max_output_tokens)} · {outputSourceLabel(props.model.max_output_source)}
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
        label={`启用 ${props.model.model_id}`}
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
    name: "缓存时间",
    hint: {
      provider: "供应商缓存时间（支持 5m / 1h / 秒数，0=关闭，留空继承默认）",
      model: "模型缓存时间（支持 5m / 1h / 秒数，0=关闭，留空继承供应商/默认）",
    },
  },
  {
    field: "interval",
    name: "保活间隔",
    hint: {
      provider: "供应商保活间隔（≥30s 且小于缓存时间，留空继承全局/自动）",
      model: "模型保活间隔（≥30s 且小于缓存时间，留空继承供应商/全局/自动）",
    },
  },
  {
    field: "count",
    name: "保活次数",
    hint: {
      provider: "供应商保活次数上限（0~10000，留空继承全局）",
      model: "模型保活次数上限（0~10000，留空继承供应商/全局）",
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
