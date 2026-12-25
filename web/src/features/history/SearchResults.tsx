import { For, Show } from "solid-js";
import { count, t } from "../../i18n/translate.ts";
import type { HistorySearch } from "./createHistorySearch.ts";
import { HitSnippet, HitSource } from "./HistoryHit.tsx";
import type { ScopedHit } from "./searchQuery.ts";

/** How the search stands: running, failed, empty, or with parts missing. */
function SearchState(props: { search: HistorySearch }) {
  const nothing = () =>
    !props.search.busy() &&
    !props.search.error() &&
    props.search.query() &&
    !props.search.hits().length &&
    !props.search.remaining().length &&
    !props.search.failed().length;
  return (
    <>
      <Show when={props.search.busy()}>
        <p role="status">{t("Searching…")}</p>
      </Show>
      <Show when={props.search.error()}>
        <p class="warn-text" role="alert">
          {props.search.error()}
        </p>
      </Show>
      <Show when={nothing()}>
        <p role="status">{t("No message found.")}</p>
      </Show>
      <Show when={props.search.failed().length}>
        <p class="warn-text" role="status">
          {count(
            props.search.failed().length,
            "{n} session could not be searched, so the results are not complete. Search again.",
            "{n} sessions could not be searched, so the results are not complete. Search again.",
          )}
        </p>
      </Show>
      <Show when={props.search.skipped() > 0}>
        <p class="muted">
          {count(props.search.skipped(), "{n} message could not be searched.", "{n} messages could not be searched.")}
        </p>
      </Show>
    </>
  );
}

export function SearchResults(props: { search: HistorySearch; onOpen: (hit: ScopedHit) => void }) {
  const moreLabel = () =>
    props.search.cross()
      ? count(props.search.remaining().length, "Search on ({n} session left)", "Search on ({n} sessions left)")
      : props.search.hits().length
        ? t("Show older results")
        : t("Nothing in this part, search on");
  return (
    <>
      <SearchState search={props.search} />
      <div class="history-search-results">
        <For each={props.search.hits()}>
          {(hit) => (
            <button class="btn-secondary history-hit" type="button" onClick={() => props.onOpen(hit)}>
              <span class="history-hit-meta">
                <HitSource hit={hit} withSession={props.search.cross()} />
                <Show when={hit.archived}>{t(" · folded or undone")}</Show>
              </span>
              <HitSnippet hit={hit} />
            </button>
          )}
        </For>
        <Show when={props.search.remaining().length}>
          <button
            class="btn-secondary"
            type="button"
            disabled={props.search.busy()}
            onClick={() => void props.search.more()}
          >
            {moreLabel()}
          </button>
        </Show>
      </div>
    </>
  );
}
