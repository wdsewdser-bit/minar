import type { ProviderSave, ProviderStatus } from "../../rpc/wire.ts";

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

const jsonText = (value: Record<string, unknown> | undefined) =>
  value && Object.keys(value).length ? JSON.stringify(value, null, 2) : "";

/** The form of a provider that exists. The key itself never comes back from the server. */
export function savedProviderDraft(p: ProviderStatus): ProviderDraft {
  return {
    id: p.provider_id,
    url: p.base_url,
    keyEnv: p.api_key_env,
    keyMode: p.key_source ?? (p.api_key_env ? "env" : "direct"),
    keepKey: !p.api_key_env && p.key_set,
    kind: p.kind,
    discoverModels: p.discover_models !== false,
    customModels: [...(p.custom_models ?? [])],
    extraBodyText: jsonText(p.extra_body),
    modelExtraText: jsonText(p.model_extra_body),
  };
}

export function looksLikeKey(value: string): boolean {
  const text = value.trim();
  return /^sk-/i.test(text) || (text.length >= 16 && /[^A-Za-z0-9_]/.test(text));
}

export function withPastedKey(d: ProviderDraft): ProviderDraft {
  return { ...d, keyMode: "direct", key: d.keyEnv.trim(), keyEnv: "" };
}

/** Keep the write-only secret out of ProviderStatus and never send both sources. */
export function providerPayload(d: ProviderDraft, models: string[]): ProviderSave {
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

export const KIND_OPTIONS = [
  { value: "chat_completions", label: "OpenAI chat" },
  { value: "responses", label: "OpenAI responses" },
  { value: "deepseek", label: "DeepSeek" },
  { value: "anthropic", label: "Anthropic" },
];

/** A provider this program calls itself, with an address and a key from the user. */
export const isNativeApi = (kind: string) => KIND_OPTIONS.some((option) => option.value === kind);

/** 保存时只回传自动拉取的模型；手动模型单独保存，避免删除后残留 / Send only discovered models; manual ones travel separately. */
export function discoveredModels(p: ProviderStatus | undefined): string[] {
  const custom = new Set(p?.custom_models ?? []);
  return (p?.models ?? []).filter((m) => !custom.has(m));
}

export const EMPTY_PROVIDER_DRAFT: ProviderDraft = {
  id: "",
  url: "",
  keyEnv: "",
  keyMode: "direct",
  kind: "chat_completions",
};
