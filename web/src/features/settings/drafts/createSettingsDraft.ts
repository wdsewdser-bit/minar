import { createSignal } from "solid-js";
import { t } from "../../../i18n/translate.ts";
import { errorText } from "../../../lib/errors.ts";
import type { SaveItem } from "../../../lib/fieldDrafts.ts";

/** State belongs to the settings shell, not the section that happens to render it. */
export function createSettingsDraft<T extends object>(options: {
  key: string;
  label: string;
  load: () => Promise<T> | undefined;
  /** The baseline is what the draft started from: only the difference belongs to the user. */
  persist: (draft: T, baseline: T) => Promise<T>;
  canSave: () => boolean;
  /** The single settings inside the draft, to name what is not saved yet. */
  fields?: ReadonlyArray<readonly [label: string, value: (draft: T) => unknown]>;
}) {
  const [baseline, setBaseline] = createSignal<T>();
  const [draft, setDraft] = createSignal<T>();
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal("");
  let loading = false;
  const dirty = () => JSON.stringify(draft()) !== JSON.stringify(baseline());
  const dirtyLabels = () => {
    const [now, before] = [draft(), baseline()];
    if (!now || !before || !dirty()) return [];
    const changed = (options.fields ?? []).filter(([, value]) => value(now) !== value(before)).map(([label]) => label);
    return changed.length ? changed : [options.label];
  };
  const sync = (value: T) => {
    setBaseline(() => value);
    setDraft(() => value);
  };
  const load = async () => {
    if (loading || baseline()) return;
    loading = true;
    setError("");
    try {
      const value = await options.load();
      if (value) sync(value);
    } catch (e) {
      setError(errorText(e));
    } finally {
      loading = false;
    }
  };
  const edit = (patch: Partial<T>) => {
    setDraft((current) => current && { ...current, ...patch });
  };
  const discard = () => {
    setDraft(() => baseline());
    setError("");
  };
  const saveItems = (): SaveItem[] => {
    const [submitted, before] = [draft(), baseline()];
    if (!submitted || !before || !dirty() || busy() || !options.canSave()) return [];
    const item = {
      key: options.key,
      label: dirtyLabels().join(t(", ")),
      run: async () => {
        setBusy(true);
        setError("");
        try {
          const value = await options.persist(submitted, before);
          setBaseline(() => value);
          setDraft((current) => (current === submitted ? value : current));
        } catch (e) {
          setError(errorText(e));
          throw e;
        } finally {
          setBusy(false);
        }
      },
    };
    return [item];
  };
  return { baseline, draft, dirty, dirtyLabels, busy, error, load, edit, discard, saveItems, canSave: options.canSave };
}
