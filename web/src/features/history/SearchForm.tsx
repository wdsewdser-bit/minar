import { onMount, Show } from "solid-js";
import type { HistorySearch } from "./createHistorySearch.ts";
import { historyQuery } from "./searchQuery.ts";

/** What to search for, and where. */
export function SearchForm(props: {
  search: HistorySearch;
  text: string;
  onText: (text: string) => void;
  /** How many sessions the directory holds. */
  sessionCount: number;
}) {
  let field!: HTMLInputElement;
  let composing = false;
  // The dialog puts the focus on its first control when it opens; this comes after it.
  onMount(() => queueMicrotask(() => field.focus({ preventScroll: true })));
  const searched = () => props.search.busy() && props.text.trim() === props.search.query();
  return (
    <>
      <form
        class="history-search-form"
        onSubmit={(e) => {
          e.preventDefault();
          const query = historyQuery(props.text);
          // Enter also confirms a word in an input method.
          if (query && !composing && !searched()) void props.search.start(query);
        }}
      >
        <input
          ref={field}
          type="search"
          aria-label="搜索会话正文"
          placeholder="关键词，支持中文"
          value={props.text}
          onInput={(e) => {
            props.onText(e.currentTarget.value);
            if (props.search.query() && props.text.trim() !== props.search.query()) props.search.reset();
          }}
          onCompositionStart={() => {
            composing = true;
          }}
          onCompositionEnd={() => {
            composing = false;
          }}
        />
        <button type="submit" class="btn-primary" disabled={!historyQuery(props.text) || searched()}>
          搜索
        </button>
      </form>
      <Show when={props.sessionCount > 1}>
        <label>
          <input
            type="checkbox"
            checked={props.search.cross()}
            onChange={(e) => {
              props.search.chooseCross(e.currentTarget.checked);
              field.focus();
            }}
          />{" "}
          跨会话（已加载目录中的 {props.sessionCount} 个会话，含归档）
        </label>
      </Show>
      <p class="muted">
        输入 2–128 个字符，区分大小写。
        {props.search.cross() ? "按目录分批查找，其他会话的结果只读。" : "仅搜索本会话保留的对话正文。"}
      </p>
    </>
  );
}
