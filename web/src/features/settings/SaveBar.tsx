import { For, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { count, rich, t } from "../../i18n/translate.ts";
import type { createSaveBar } from "./createSaveBar.ts";

/** Names what is not saved yet, saves it, and reports the result of each part. */
export function SaveBar(props: { bar: ReturnType<typeof createSaveBar> }) {
  const { dirtyLabels, savingLabels, saving, locked, results, summary, save, discard, clear } = props.bar;
  return (
    <Show when={dirtyLabels().length > 0 || saving() || results().length > 0}>
      <div
        class={`savebar settings-savebar tone-${saving() ? "saving" : summary().tone}`}
        role="region"
        aria-label={t("Save")}
      >
        <div class="savebar-msg" role="status">
          <Show
            when={!saving()}
            fallback={<span>{rich("Saving: {names}", { names: savingLabels()?.join(t(", ")) })}</span>}
          >
            <Show when={dirtyLabels().length > 0}>
              <span>
                {count(dirtyLabels().length, "{n} unsaved change: {names}", "{n} unsaved changes: {names}", {
                  names: dirtyLabels().join(t(", ")),
                })}
              </span>
            </Show>
            <Show when={results().length > 0}>
              <span class={`save-summary ${summary().tone}`}>{summary().text}</span>
              <details class="save-details">
                <summary>{t("All results")}</summary>
                <ul>
                  <For each={results()}>
                    {(r) => (
                      <li class={r.ok ? "ok" : "fail"}>
                        {rich("{icon} {label}: {message}", {
                          icon: <Icon name={r.ok ? "check" : "alert"} size={13} />,
                          label: r.label,
                          message: r.message,
                        })}
                      </li>
                    )}
                  </For>
                </ul>
              </details>
            </Show>
          </Show>
        </div>
        <Show
          when={saving() || dirtyLabels().length > 0}
          fallback={
            <button type="button" class="btn-ghost btn-sm" onClick={clear}>
              {t("Close")}
            </button>
          }
        >
          <button type="button" class="btn-secondary btn-sm" disabled={locked()} onClick={discard}>
            {t("Discard")}
          </button>
          <button type="button" class="btn-primary btn-sm" disabled={locked()} onClick={() => void save()}>
            {t("Save")}
          </button>
        </Show>
      </div>
    </Show>
  );
}
