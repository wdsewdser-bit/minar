import { t } from "../../i18n/translate.ts";
import type { ProviderSave, ProviderStatus } from "../../rpc/wire.ts";

export interface ProviderDraft {
  id: string;
  url: string;
  keyEnv: string;
  keyMode?: "env" | "direct";
  key?: string;
  keepKey?: boolean;
  kind: string;
  /** Manually added model ids. */
  customModels?: string[];
  /** Auto-discover models from /models; default on. */
  discoverModels?: boolean;
  /** Channel-level custom request JSON text. */
  extraBodyText?: string;
  /** Per-model custom JSON text. */
  modelExtraText?: string;
}

/** Harness-owned keys that custom parameters may not set. */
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

/** A model id: 1 to 200 characters without spaces or control characters; @ / : . are allowed. */
export function isValidModelId(id: string): boolean {
  return id.length > 0 && [...id].length <= 200 && !/[\s\u0000-\u001f\u007f]/.test(id);
}

/** Add one manual model id. */
export function addCustomModel(list: string[], raw: string): { list: string[]; error?: string } {
  const id = raw.trim();
  if (!isValidModelId(id))
    return { list, error: t("A model ID has 1 to 200 characters, without spaces or control characters") };
  if (list.includes(id)) return { list, error: t("This model ID is already in the list") };
  return { list: [...list, id] };
}

export type JsonObjectResult = { ok: true; value: Record<string, unknown> | undefined } | { ok: false; error: string };

const isPlainObject = (v: unknown): v is Record<string, unknown> =>
  typeof v === "object" && v !== null && !Array.isArray(v);

function protectedKey(o: Record<string, unknown>): string | undefined {
  return Object.keys(o).find((k) => PROTECTED_BODY_KEYS.includes(k));
}

/** Parameters of the whole channel: empty means not set; else a JSON object without protected keys. */
export function parseExtraBody(text: string | undefined): JsonObjectResult {
  const json = (text ?? "").trim();
  if (!json) return { ok: true, value: undefined };
  let v: unknown;
  try {
    v = JSON.parse(json);
  } catch {
    return { ok: false, error: t("The extra request parameters are not valid JSON") };
  }
  if (!isPlainObject(v))
    return {
      ok: false,
      error: t("The extra request parameters must be a JSON object, for example {example}", {
        example: '{"service_tier":"flex"}',
      }),
    };
  const bad = protectedKey(v);
  if (bad) return { ok: false, error: t("The parameter {name} belongs to Minar and cannot be set", { name: bad }) };
  return { ok: true, value: v };
}

/** Parameters per model: {model id: {...}}, each an object without protected keys. */
export function parseModelExtraBody(text: string | undefined): JsonObjectResult {
  const json = (text ?? "").trim();
  if (!json) return { ok: true, value: undefined };
  let v: unknown;
  try {
    v = JSON.parse(json);
  } catch {
    return { ok: false, error: t("The parameters for single models are not valid JSON") };
  }
  if (!isPlainObject(v))
    return {
      ok: false,
      error: t("The parameters for single models must be a JSON object like {example}", {
        example: `{"${t("model ID")}": {...}}`,
      }),
    };
  for (const [id, body] of Object.entries(v)) {
    if (!isValidModelId(id)) return { ok: false, error: t("The model ID “{model}” is not valid", { model: id }) };
    if (!isPlainObject(body))
      return { ok: false, error: t("The parameters of the model “{model}” must be a JSON object", { model: id }) };
    const bad = protectedKey(body);
    if (bad)
      return {
        ok: false,
        error: t("The parameter {name} of the model “{model}” belongs to Minar and cannot be set", {
          model: id,
          name: bad,
        }),
      };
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
  if (!/^[A-Za-z0-9_-]+$/.test(d.id)) return t("The ID of a provider has only letters, digits, _ and -");
  try {
    const u = new URL(d.url);
    if (!/^https?:$/.test(u.protocol)) return t("The address must begin with http:// or https://");
  } catch {
    return t("The address is not a valid URL");
  }
  const extra = parseExtraBody(d.extraBodyText);
  if (!extra.ok) return extra.error;
  const perModel = parseModelExtraBody(d.modelExtraText);
  if (!perModel.ok) return perModel.error;
  if (d.discoverModels === false && !(d.customModels ?? []).length)
    return t("The list of models is not fetched, so add at least one model ID by hand");
  if ((d.customModels ?? []).some((m) => !isValidModelId(m)))
    return t("One of the model IDs added by hand is not valid");
  if (d.keyMode === "direct") return d.key?.trim() || d.keepKey ? null : t("Enter the key");
  if (looksLikeKey(d.keyEnv))
    return t("This field needs the name of an environment variable. To enter a key, choose “Type the key”");
  if (!/^[A-Za-z0-9_]+$/.test(d.keyEnv.trim()))
    return t("The name of the variable has only letters, digits and _ (the name, not the key itself)");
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

/**
 * Only discovered models go back; manual ones are stored apart, so that none stays behind after it was
 * deleted.
 */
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
