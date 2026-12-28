import { count, t } from "../../i18n/translate.ts";
import { errorText } from "../../lib/errors.ts";
import type { SaveItem } from "../../lib/fieldDrafts.ts";
import { applyPreset, normalizeFeatures, sameFeature } from "../../state/features.ts";
import type { FeaturePreset, HarnessFeatures } from "../../types.ts";

/** Settings that are edited as a draft and saved with the bar at the bottom of the page. */
export interface DraftGroup {
  /** The names of what is not saved yet. */
  dirtyLabels: () => string[];
  /** One item per request. */
  saveItems: () => SaveItem[];
  discard: () => void;
  /** A request of its own is on its way: neither save nor discard now. */
  busy?: () => boolean;
}

/** An unsaved form with a save button of its own. The bar can only close it. */
export interface OpenForm {
  close: () => void;
}

export interface SaveResult {
  key: string;
  label: string;
  ok: boolean;
  message: string;
}

/** Run sequentially; one failure does not stop the rest. */
export async function runSaveItems(items: SaveItem[]): Promise<SaveResult[]> {
  const results: SaveResult[] = [];
  for (const item of items) {
    try {
      const note = await item.run();
      results.push({ key: item.key, label: item.label, ok: true, message: note || t("Saved.") });
    } catch (err) {
      results.push({
        key: item.key,
        label: item.label,
        ok: false,
        message: item.describeError ? item.describeError(err) : errorText(err),
      });
    }
  }
  return results;
}

/** Only clear the submitted credential, and only after the server accepts it. */
export async function saveWithSecret<T>(
  secret: string,
  save: (key?: string) => Promise<T>,
  update: (fn: (current: string) => string) => void,
): Promise<T> {
  const result = await save(secret.trim() ? secret : undefined);
  update((current) => (current === secret ? "" : current));
  return result;
}

/** Explicit save-and-check forms report the same result beside the form. */
export async function saveSetting(key: string, run: SaveItem["run"]): Promise<string> {
  const [result] = await runSaveItems([{ key, label: key, run }]);
  if (!result.ok) throw new Error(result.message);
  return result.message;
}

export interface SaveSummary {
  tone: "ok" | "partial" | "error" | "idle";
  text: string;
}

/** Only all-success says saved; partial names failures. */
export function summarizeSave(results: SaveResult[]): SaveSummary {
  if (results.length === 0) return { tone: "idle", text: "" };
  const failed = results.filter((r) => !r.ok);
  if (failed.length === 0)
    return { tone: "ok", text: count(results.length, "{n} setting saved", "{n} settings saved") };
  if (failed.length === results.length)
    return { tone: "error", text: t("Not saved: {names}", { names: failed.map((r) => r.label).join(t(", ")) }) };
  return {
    tone: "partial",
    text: t("{saved} saved, {failed} not saved ({names})", {
      saved: results.length - failed.length,
      failed: failed.length,
      names: failed.map((r) => r.label).join(t(", ")),
    }),
  };
}

/** Keys that differ between saved and draft features. */
export function featurePatch(saved: HarnessFeatures, draft: HarnessFeatures): Partial<HarnessFeatures> {
  const s = normalizeFeatures(saved);
  const d = normalizeFeatures(draft);
  const patch: Record<string, unknown> = {};
  for (const key of Object.keys(d) as Array<keyof HarnessFeatures>) {
    if (!sameFeature(d, s, key)) patch[key] = d[key];
  }
  return patch as Partial<HarnessFeatures>;
}

export type FeatureSaveRequest =
  { kind: "preset"; preset: FeaturePreset } | { kind: "patch"; patch: Partial<HarnessFeatures> };

/** Save as a preset only when the draft still equals it, otherwise submit just the changed keys. */
export function featureSaveRequest(
  saved: HarnessFeatures,
  draft: HarnessFeatures,
  preset: FeaturePreset | null,
): FeatureSaveRequest | null {
  if (preset && Object.keys(featurePatch(applyPreset(preset), draft)).length === 0) return { kind: "preset", preset };
  const patch = featurePatch(saved, draft);
  return Object.keys(patch).length > 0 ? { kind: "patch", patch } : null;
}
