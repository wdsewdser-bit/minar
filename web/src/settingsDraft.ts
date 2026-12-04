import { createSignal } from "solid-js";
import { errorText, type SaveItem } from "./settingsSave.ts";

/** State belongs to the settings shell, not the section that happens to render it. */
export function createSettingsDraft<T extends object>(options: {
  key: string;
  label: string;
  load: () => Promise<T> | undefined;
  persist: (draft: T) => Promise<T>;
  canSave: () => boolean;
}) {
  const [baseline, setBaseline] = createSignal<T>();
  const [draft, setDraft] = createSignal<T>();
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal("");
  const [saved, setSaved] = createSignal(false);
  let loading = false;
  const dirty = () => JSON.stringify(draft()) !== JSON.stringify(baseline());
  const sync = (value: T) => { setBaseline(() => value); setDraft(() => value); };
  const load = async () => {
    if (loading || baseline()) return;
    loading = true;
    setError("");
    try { const value = await options.load(); if (value) sync(value); }
    catch (e) { setError(errorText(e)); }
    finally { loading = false; }
  };
  const edit = (patch: Partial<T>) => {
    setDraft(current => current && { ...current, ...patch });
    setSaved(false);
  };
  const discard = () => { setDraft(() => baseline()); setError(""); setSaved(false); };
  const saveItem = (): SaveItem | undefined => {
    const submitted = draft();
    if (!submitted || !dirty() || busy() || !options.canSave()) return;
    return { key: options.key, label: options.label, run: async () => {
      setBusy(true);
      setError("");
      try {
        const value = await options.persist(submitted);
        setBaseline(() => value);
        setDraft(current => current === submitted ? value : current);
        setSaved(!dirty());
      } catch (e) {
        setError(errorText(e));
        throw e;
      } finally { setBusy(false); }
    } };
  };
  const save = async () => { try { await saveItem()?.run(); } catch { /* shown inline */ } };
  return { draft, dirty, busy, error, saved, load, edit, discard, saveItem, save, canSave: options.canSave };
}
