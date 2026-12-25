import { onMount, Show } from "solid-js";
import { t } from "../../i18n/translate.ts";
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
          aria-label={t("Search the text of the sessions")}
          placeholder={t("Words to look for")}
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
          {t("Search")}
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
          {t("All sessions ({n} in the loaded list, with the archived ones)", { n: props.sessionCount })}
        </label>
      </Show>
      <p class="muted">
        {t("2 to 128 characters. Upper and lower case matter. ")}
        {props.search.cross()
          ? t("The list is searched in parts. Results of other sessions are read only.")
          : t("Only the text that this session keeps is searched.")}
      </p>
    </>
  );
}
