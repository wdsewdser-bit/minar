import { errorText } from "../../lib/errors.ts";
import type { SaveItem } from "../../lib/fieldDrafts.ts";
import { applyPreset, normalizeFeatures } from "../../state/features.ts";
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

/** 顺序执行，单项失败不影响其他项 / Run sequentially; one failure does not stop the rest. */
export async function runSaveItems(items: SaveItem[]): Promise<SaveResult[]> {
  const results: SaveResult[] = [];
  for (const item of items) {
    try {
      const note = await item.run();
      results.push({ key: item.key, label: item.label, ok: true, message: note || "已保存" });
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

/** 只有全部成功才说“已保存”；部分成功必须点名失败项 / Only all-success says saved; partial names failures. */
export function summarizeSave(results: SaveResult[]): SaveSummary {
  if (results.length === 0) return { tone: "idle", text: "" };
  const failed = results.filter((r) => !r.ok);
  if (failed.length === 0) return { tone: "ok", text: `已保存 ${results.length} 项` };
  if (failed.length === results.length)
    return { tone: "error", text: `保存失败：${failed.map((r) => r.label).join("、")}` };
  return {
    tone: "partial",
    text: `部分保存失败：${results.length - failed.length} 项成功，${failed.length} 项失败（${failed.map((r) => r.label).join("、")}）`,
  };
}

/** 草稿与已保存值的差异 / Keys that differ between saved and draft features. */
export function featurePatch(saved: HarnessFeatures, draft: HarnessFeatures): Partial<HarnessFeatures> {
  const s = normalizeFeatures(saved);
  const d = normalizeFeatures(draft);
  const patch: Record<string, unknown> = {};
  for (const key of Object.keys(d) as Array<keyof HarnessFeatures>) {
    if (d[key] !== s[key]) patch[key] = d[key];
  }
  return patch as Partial<HarnessFeatures>;
}

export type FeatureSaveRequest =
  { kind: "preset"; preset: FeaturePreset } | { kind: "patch"; patch: Partial<HarnessFeatures> };

/**
 * 预设原样未改时按预设保存，否则只提交改动的键 / Save as a preset only when the draft still equals it,
 * otherwise submit just the changed keys.
 */
export function featureSaveRequest(
  saved: HarnessFeatures,
  draft: HarnessFeatures,
  preset: FeaturePreset | null,
): FeatureSaveRequest | null {
  if (preset && Object.keys(featurePatch(applyPreset(preset), draft)).length === 0) return { kind: "preset", preset };
  const patch = featurePatch(saved, draft);
  return Object.keys(patch).length > 0 ? { kind: "patch", patch } : null;
}
