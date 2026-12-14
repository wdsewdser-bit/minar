import { applyPreset, normalizeFeatures } from "./settingsCore.ts";
import type { FeaturePreset, HarnessFeatures, TierBindingInfo } from "./types.ts";

/**
 * 设置页的统一保存不是事务：决策、档位、功能、供应商各走独立接口，逐项执行逐项报告 /
 * The save bar is not atomic: each dirty section calls its own RPC and reports on its own.
 */
export interface SaveItem {
  key: string;
  label: string;
  run: () => Promise<string | void>;
  /** 失败文案改写，例如密钥相关错误不回显原文 / Rewrite failures, e.g. never echo secrets. */
  describeError?: (err: unknown) => string;
}
export interface SaveResult {
  key: string;
  label: string;
  ok: boolean;
  message: string;
}

export function errorText(err: unknown): string {
  return err instanceof Error ? err.message : String(err);
}

/** 顺序执行，单项失败不影响其他项 / Run sequentially; one failure does not stop the rest. */
export async function runSaveItems(items: SaveItem[]): Promise<SaveResult[]> {
  const results: SaveResult[] = [];
  for (const item of items) {
    try {
      const note = await item.run();
      results.push({ key: item.key, label: item.label, ok: true, message: note || "已保存" });
    } catch (err) {
      results.push({ key: item.key, label: item.label, ok: false, message: item.describeError ? item.describeError(err) : errorText(err) });
    }
  }
  return results;
}

/** Only clear the submitted credential, and only after the server accepts it. */
export async function saveWithSecret<T>(secret: string, save: (key?: string) => Promise<T>,
  update: (fn: (current: string) => string) => void): Promise<T> {
  const result = await save(secret.trim() ? secret : undefined);
  update(current => current === secret ? "" : current);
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
  if (failed.length === results.length) return { tone: "error", text: `保存失败：${failed.map((r) => r.label).join("、")}` };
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

/**
 * 预设原样未改时按预设保存，否则只提交改动的键 / Save as a preset only when the draft still equals it,
 * otherwise submit just the changed keys.
 */
export function featureSaveRequest(
  saved: HarnessFeatures,
  draft: HarnessFeatures,
  preset: FeaturePreset | null,
): { kind: "preset"; preset: FeaturePreset } | { kind: "patch"; patch: Partial<HarnessFeatures> } | null {
  if (preset && Object.keys(featurePatch(applyPreset(preset), draft)).length === 0) return { kind: "preset", preset };
  const patch = featurePatch(saved, draft);
  return Object.keys(patch).length > 0 ? { kind: "patch", patch } : null;
}

export function sameBinding(a: TierBindingInfo | undefined, b: TierBindingInfo | undefined): boolean {
  return JSON.stringify(a ?? null) === JSON.stringify(b ?? null);
}

export interface ProviderDraft {
  id: string;
  url: string;
  keyEnv: string;
  keyMode?: "env" | "direct";
  key?: string;
  keepKey?: boolean;
  kind: string;
}

export function looksLikeKey(value: string): boolean {
  const text = value.trim();
  return /^sk-/i.test(text) || (text.length >= 16 && /[^A-Za-z0-9_]/.test(text));
}

export function usePastedKey(d: ProviderDraft): ProviderDraft {
  return { ...d, keyMode: "direct", key: d.keyEnv.trim(), keyEnv: "" };
}

/** Keep the write-only secret out of ProviderStatus and never send both sources. */
export function providerPayload(d: ProviderDraft, models: string[]) {
  const direct = d.keyMode === "direct";
  return {
    id: d.id.trim(), kind: d.kind, base_url: d.url.trim(), models,
    api_key_env: direct ? "" : d.keyEnv.trim(),
    ...(direct && d.key?.trim() ? { api_key: d.key.trim() } : {}),
  };
}
export type ProviderSave = ReturnType<typeof providerPayload>;

export function validateProviderDraft(d: ProviderDraft): string | null {
  if (!/^[A-Za-z0-9_-]+$/.test(d.id)) return "供应商 ID 只能包含字母、数字、下划线和连字符";
  try {
    const u = new URL(d.url);
    if (!/^https?:$/.test(u.protocol)) return "地址必须以 http:// 或 https:// 开头";
  } catch {
    return "地址不是有效的 URL";
  }
  if (d.keyMode === "direct") return d.key?.trim() || d.keepKey ? null : "请填写密钥";
  if (looksLikeKey(d.keyEnv)) return "这里需要环境变量名，粘贴密钥请改用直接填写密钥";
  if (!/^[A-Za-z0-9_]+$/.test(d.keyEnv.trim())) return "密钥环境变量名只能包含字母、数字和下划线（填变量名，不是密钥值）";
  return null;
}
