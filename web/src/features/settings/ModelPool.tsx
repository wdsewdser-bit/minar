import { Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { KeyedFor } from "../../components/KeyedFor.tsx";
import { LoadError } from "../../components/LoadError.tsx";
import { Popover } from "../../components/Popover.tsx";
import { t } from "../../i18n/translate.ts";
import { formatTokens } from "../../lib/format/tokens.ts";
import { createModelPool, type ModelPoolSource, type ModelPoolState } from "./createModelPool.ts";
import { ModelPoolGroup } from "./ModelPoolGroup.tsx";

/**
 * All models in one list, each with a switch and its limits. A model that is switched off is offered neither in the
 * chat nor for a tier. The server keeps the state, so the command line shows the same.
 */
export function ModelPool(props: ModelPoolSource) {
  const pool = createModelPool(props);
  const summary = () => {
    const items = pool.items();
    if (!items) return pool.loadError() ? t("The models could not be read") : t("Reading the models…");
    return t("{on} of {all} models are on", { on: items.filter(pool.isEnabled).length, all: items.length });
  };
  return (
    <div class="pool-row">
      <div class="row-l">
        <div>{t("Available models")}</div>
        <div class="row-d">
          {t(
            "A model that is off is hidden from the chat and from the second models of the tiers. The history is kept. The server stores this, for the command line and this page alike.",
          )}
        </div>
      </div>
      <Popover
        ariaLabel={t("Manage available models")}
        value={summary()}
        triggerClass="select-trigger pool-trigger"
        panelClass="pool-popover"
        placement="bottom-end"
        width={760}
        focusSelector="input"
        // The keyboard of a phone resizes and scrolls the page; typing into a field must not close the list.
        explicitDismissal
        label={
          <>
            <span class="select-v">{summary()}</span>
            <Icon name="down" size={13} class="select-caret" />
          </>
        }
      >
        {() => <PoolPanel pool={pool} />}
      </Popover>
    </div>
  );
}

function PoolPanel(props: { pool: ModelPoolState }) {
  const { items, query, setQuery, groups, error, loadError, reload, globalOutput } = props.pool;
  return (
    <div class="pool-panel">
      <input
        class="mt-search"
        type="search"
        aria-label={t("Search models")}
        placeholder={t("Search for a model or a provider")}
        value={query()}
        onInput={(e) => setQuery(e.currentTarget.value)}
      />
      <p class="pool-foot muted">
        {t(
          "Models without a known output limit use the global default, {limit}. Change it in “Features and context”. What counts first: the setting of the model, then its known limit, then the global default.",
          { limit: formatTokens(globalOutput()) },
        )}
      </p>
      <Show when={error()}>
        <p class="inline-alert" role="alert">
          <Icon name="alert" size={14} />
          {error()}
        </p>
      </Show>
      <Show when={loadError()}>
        <LoadError message={t("Could not be read: {error}", { error: loadError() })} onRetry={() => void reload()} />
      </Show>
      <div class="pool-list">
        <KeyedFor
          each={groups()}
          by={([provider]) => provider}
          fallback={
            <Show when={items() || !loadError()}>
              <p class="empty-hint">{items() ? t("No models match") : t("Reading…")}</p>
            </Show>
          }
        >
          {(group) => <ModelPoolGroup pool={props.pool} provider={group()[0]} models={group()[1]} />}
        </KeyedFor>
      </div>
      <p class="pool-foot muted">
        {t(
          "A model that a tier uses cannot be switched off. Choose another model for the tier below first. Cache lifetime: 5m, 1h or seconds, 0 = off, empty = inherited. Keep-warm interval: at least 30 s and shorter than the cache lifetime. The Claude and Anthropic channels only know 5m (300 s) and 1h (3600 s): any other value stops keeping warm there, and requests use the standard lifetime. On the other channels it only sets the timing.",
        )}
      </p>
    </div>
  );
}
