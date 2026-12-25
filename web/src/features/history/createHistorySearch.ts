import { batch, createSignal, onCleanup } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { errorText } from "../../lib/errors.ts";
import { type HistoryClient, type HistoryTarget, type ScopedHit, searchHistoryBatch } from "./searchQuery.ts";

export type HistorySearch = ReturnType<typeof createHistorySearch>;

/** The search in one session or in all of the directory. An answer counts only for the search that asked for it. */
export function createHistorySearch(options: {
  sessionId: () => string;
  sessions: () => readonly HistoryTarget[];
  client: () => HistoryClient;
}) {
  const [query, setQuery] = createSignal("");
  const [cross, setCross] = createSignal(false);
  const [hits, setHits] = createSignal<ScopedHit[]>([]);
  const [remaining, setRemaining] = createSignal<HistoryTarget[]>([]);
  const [failed, setFailed] = createSignal<HistoryTarget[]>([]);
  const [skipped, setSkipped] = createSignal(0);
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal("");
  let generation = 0;
  onCleanup(() => generation++);

  const reset = () => {
    generation++;
    batch(() => {
      setBusy(false);
      setQuery("");
      setHits([]);
      setRemaining([]);
      setFailed([]);
      setSkipped(0);
      setError("");
    });
  };
  /** The sessions to look through, this one first. */
  const targets = (): HistoryTarget[] => {
    const id = options.sessionId();
    const here = options.sessions().find((s) => s.session_id === id) ?? { session_id: id, title: t("This session") };
    return cross() ? [here, ...options.sessions().filter((s) => s.session_id !== id)] : [here];
  };
  const run = async (from: HistoryTarget[]) => {
    const own = ++generation;
    const current = () => own === generation;
    setBusy(true);
    setError("");
    try {
      const page = await searchHistoryBatch(options.client(), query(), from, current);
      if (!page || !current()) return;
      batch(() => {
        setHits((old) => [...old, ...page.hits]);
        setRemaining(page.remaining);
        setFailed((old) => [...old, ...page.failed]);
        setSkipped((old) => old + page.skipped);
      });
    } catch (e) {
      if (current()) setError(errorText(e));
    } finally {
      if (current()) setBusy(false);
    }
  };
  return {
    query,
    hits,
    cross,
    remaining,
    failed,
    skipped,
    busy,
    error,
    reset,
    chooseCross: (on: boolean) => {
      setCross(on);
      reset();
    },
    start: (text: string) => {
      reset();
      setQuery(text);
      return run(targets());
    },
    more: async () => {
      if (!busy()) await run(remaining());
    },
  };
}
