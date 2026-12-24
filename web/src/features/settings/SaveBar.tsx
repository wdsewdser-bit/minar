import { For, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import type { createSaveBar } from "./createSaveBar.ts";

/** Names what is not saved yet, saves it, and reports the result of each part. */
export function SaveBar(props: { bar: ReturnType<typeof createSaveBar> }) {
  const { dirtyLabels, savingLabels, saving, locked, results, summary, save, discard, clear } = props.bar;
  return (
    <Show when={dirtyLabels().length > 0 || saving() || results().length > 0}>
      <div
        class={`savebar settings-savebar tone-${saving() ? "saving" : summary().tone}`}
        role="region"
        aria-label="保存"
      >
        <div class="savebar-msg" role="status">
          <Show when={!saving()} fallback={<span>正在保存：{savingLabels()?.join("、")}</span>}>
            <Show when={dirtyLabels().length > 0}>
              <span>
                有 {dirtyLabels().length} 项未保存：{dirtyLabels().join("、")}
              </span>
            </Show>
            <Show when={results().length > 0}>
              <span class={`save-summary ${summary().tone}`}>{summary().text}</span>
              <details class="save-details">
                <summary>逐项结果</summary>
                <ul>
                  <For each={results()}>
                    {(r) => (
                      <li class={r.ok ? "ok" : "fail"}>
                        <Icon name={r.ok ? "check" : "alert"} size={13} /> {r.label}：{r.message}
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
              关闭
            </button>
          }
        >
          <button type="button" class="btn-secondary btn-sm" disabled={locked()} onClick={discard}>
            放弃
          </button>
          <button type="button" class="btn-primary btn-sm" disabled={locked()} onClick={() => void save()}>
            保存
          </button>
        </Show>
      </div>
    </Show>
  );
}
