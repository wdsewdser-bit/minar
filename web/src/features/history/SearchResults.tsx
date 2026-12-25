import { For, Show } from "solid-js";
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
        <p role="status">正在搜索…</p>
      </Show>
      <Show when={props.search.error()}>
        <p class="warn-text" role="alert">
          {props.search.error()}
        </p>
      </Show>
      <Show when={nothing()}>
        <p role="status">没有找到匹配的消息。</p>
      </Show>
      <Show when={props.search.failed().length}>
        <p class="warn-text" role="status">
          {props.search.failed().length} 个会话搜索失败，结果不完整，请重新搜索。
        </p>
      </Show>
      <Show when={props.search.skipped() > 0}>
        <p class="muted">有 {props.search.skipped()} 条消息正文未能纳入搜索。</p>
      </Show>
    </>
  );
}

export function SearchResults(props: { search: HistorySearch; onOpen: (hit: ScopedHit) => void }) {
  const moreLabel = () =>
    props.search.cross()
      ? `继续查找（还有 ${props.search.remaining().length} 个会话未查完）`
      : props.search.hits().length
        ? "查看更早的结果"
        : "本批无匹配，继续搜索";
  return (
    <>
      <SearchState search={props.search} />
      <div class="history-search-results">
        <For each={props.search.hits()}>
          {(hit) => (
            <button class="btn-secondary history-hit" type="button" onClick={() => props.onOpen(hit)}>
              <span class="history-hit-meta">
                <HitSource hit={hit} withSession={props.search.cross()} />
                <Show when={hit.archived}> · 曾折叠或回退</Show>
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
