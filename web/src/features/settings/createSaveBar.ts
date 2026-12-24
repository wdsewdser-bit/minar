import { createEffect, createMemo, createSignal, onCleanup } from "solid-js";
import { type DraftGroup, runSaveItems, type SaveResult, summarizeSave } from "./settingsSave.ts";

const SUCCESS_SHOWN_MS = 10_000;

/** Saves the drafts of all sections together, and says what became of each. */
export function createSaveBar(groups: readonly DraftGroup[]) {
  const [savingLabels, setSavingLabels] = createSignal<string[]>();
  const [results, setResults] = createSignal<SaveResult[]>([]);
  const dirtyLabels = createMemo(() => groups.flatMap((group) => group.dirtyLabels()));
  const summary = createMemo(() => summarizeSave(results()));
  const saving = () => !!savingLabels();
  const locked = () => saving() || groups.some((group) => group.busy?.());
  createEffect(() => {
    if (summary().tone !== "ok") return;
    const timer = setTimeout(() => setResults([]), SUCCESS_SHOWN_MS);
    onCleanup(() => clearTimeout(timer));
  });
  const save = async () => {
    const items = locked() ? [] : groups.flatMap((group) => group.saveItems());
    if (!items.length) return;
    setSavingLabels(dirtyLabels());
    try {
      setResults(await runSaveItems(items));
    } finally {
      setSavingLabels(undefined);
    }
  };
  const discard = () => {
    for (const group of groups) group.discard();
    setResults([]);
  };
  return { dirtyLabels, savingLabels, saving, locked, results, summary, save, discard, clear: () => setResults([]) };
}
