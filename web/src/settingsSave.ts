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
  /** 手动添加的模型 ID（与自动拉取的分开） / Manually added model ids. */
  customModels?: string[];
  /** 自动获取模型列表，缺省为开启 / Auto-discover models from /models; default on. */
  discoverModels?: boolean;
  /** 渠道级自定义请求参数（JSON 文本） / Channel-level custom request JSON text. */
  extraBodyText?: string;
  /** 模型级自定义请求参数：{模型ID: {...}} 的 JSON 文本 / Per-model custom JSON text. */
  modelExtraText?: string;
}

/** 由 harness 管理、不允许自定义覆盖的顶层键 / Harness-owned keys that custom parameters may not set. */
export const PROTECTED_BODY_KEYS = [
  "model",
  "messages",
  "input",
  "tools",
  "stream",
  "stream_options",
  "tool_choice",
  "system",
  "instructions",
];

/** 模型 ID：非空、至多 200 字符、不含空白和控制字符；允许 @ / : . 等。 */
export function isValidModelId(id: string): boolean {
  return id.length > 0 && [...id].length <= 200 && !/[\s\u0000-\u001f\u007f]/.test(id);
}

/** 添加一个手动模型 ID；返回新列表或错误 / Add one manual model id. */
export function addCustomModel(list: string[], raw: string): { list: string[]; error?: string } {
  const id = raw.trim();
  if (!isValidModelId(id)) return { list, error: "模型 ID 不能为空、不能含空白或控制字符，最长 200 个字符" };
  if (list.includes(id)) return { list, error: "该模型 ID 已添加" };
  return { list: [...list, id] };
}

export type JsonObjectResult = { ok: true; value: Record<string, unknown> | undefined } | { ok: false; error: string };

const isPlainObject = (v: unknown): v is Record<string, unknown> =>
  typeof v === "object" && v !== null && !Array.isArray(v);
function protectedKey(o: Record<string, unknown>): string | undefined {
  return Object.keys(o).find((k) => PROTECTED_BODY_KEYS.includes(k));
}

/** 渠道级参数：空文本表示未设置；必须是 JSON 对象且不含受保护键。 */
export function parseExtraBody(text: string | undefined): JsonObjectResult {
  const t = (text ?? "").trim();
  if (!t) return { ok: true, value: undefined };
  let v: unknown;
  try {
    v = JSON.parse(t);
  } catch {
    return { ok: false, error: "自定义请求参数不是有效的 JSON" };
  }
  if (!isPlainObject(v)) return { ok: false, error: '自定义请求参数必须是 JSON 对象，例如 {"service_tier":"flex"}' };
  const bad = protectedKey(v);
  if (bad) return { ok: false, error: `参数 ${bad} 由系统管理，不能自定义` };
  return { ok: true, value: v };
}

/** 模型级参数：{模型ID: {...}}，每项都是不含受保护键的对象。 */
export function parseModelExtraBody(text: string | undefined): JsonObjectResult {
  const t = (text ?? "").trim();
  if (!t) return { ok: true, value: undefined };
  let v: unknown;
  try {
    v = JSON.parse(t);
  } catch {
    return { ok: false, error: "模型级参数不是有效的 JSON" };
  }
  if (!isPlainObject(v)) return { ok: false, error: '模型级参数必须是 {"模型ID": {...}} 形式的 JSON 对象' };
  for (const [id, body] of Object.entries(v)) {
    if (!isValidModelId(id)) return { ok: false, error: `模型 ID「${id}」无效` };
    if (!isPlainObject(body)) return { ok: false, error: `模型「${id}」的参数必须是 JSON 对象` };
    const bad = protectedKey(body);
    if (bad) return { ok: false, error: `模型「${id}」的参数 ${bad} 由系统管理，不能自定义` };
  }
  return { ok: true, value: v };
}

/** 编辑已有供应商时，把后端状态转成表单里的三项自定义字段。 */
export function customDraftFields(p: {
  discover_models?: boolean;
  custom_models?: string[];
  extra_body?: Record<string, unknown>;
  model_extra_body?: Record<string, unknown>;
}) {
  return {
    discoverModels: p.discover_models !== false,
    customModels: [...(p.custom_models ?? [])],
    extraBodyText: p.extra_body && Object.keys(p.extra_body).length ? JSON.stringify(p.extra_body, null, 2) : "",
    modelExtraText:
      p.model_extra_body && Object.keys(p.model_extra_body).length ? JSON.stringify(p.model_extra_body, null, 2) : "",
  };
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
    id: d.id.trim(),
    kind: d.kind,
    base_url: d.url.trim(),
    // With discovery off the cached/discovered list is not configuration: send none.
    models: d.discoverModels === false ? [] : models,
    api_key_env: direct ? "" : d.keyEnv.trim(),
    ...(direct && d.key?.trim() ? { api_key: d.key.trim() } : {}),
    ...customPayload(d),
  };
}
function customPayload(d: ProviderDraft) {
  const extra = parseExtraBody(d.extraBodyText);
  const perModel = parseModelExtraBody(d.modelExtraText);
  return {
    custom_models: d.customModels ?? [],
    ...(d.discoverModels === false ? { discover_models: false } : {}),
    ...(extra.ok && extra.value ? { extra_body: extra.value } : {}),
    ...(perModel.ok && perModel.value ? { model_extra_body: perModel.value } : {}),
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
  const extra = parseExtraBody(d.extraBodyText);
  if (!extra.ok) return extra.error;
  const perModel = parseModelExtraBody(d.modelExtraText);
  if (!perModel.ok) return perModel.error;
  if (d.discoverModels === false && !(d.customModels ?? []).length)
    return "已关闭自动获取模型列表，请至少手动添加一个模型 ID";
  if ((d.customModels ?? []).some((m) => !isValidModelId(m))) return "存在无效的手动模型 ID";
  if (d.keyMode === "direct") return d.key?.trim() || d.keepKey ? null : "请填写密钥";
  if (looksLikeKey(d.keyEnv)) return "这里需要环境变量名，粘贴密钥请改用直接填写密钥";
  if (!/^[A-Za-z0-9_]+$/.test(d.keyEnv.trim()))
    return "密钥环境变量名只能包含字母、数字和下划线（填变量名，不是密钥值）";
  return null;
}
