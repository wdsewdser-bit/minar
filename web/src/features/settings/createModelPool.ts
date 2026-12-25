import { createEffect, createMemo, createSignal, on } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { errorText, rawError } from "../../lib/errors.ts";
import type { FieldDrafts } from "../../lib/fieldDrafts.ts";
import {
  formatTokens,
  parseContextWindowInput,
  parseOutputLimitInput,
  type TokenInput,
  tokenInput,
} from "../../lib/format/tokens.ts";
import type { ModelListResponse, ModelPoolItem } from "../../types.ts";
import { modelLabel } from "../providers/providerStatus.ts";
import type { KeepaliveDraft } from "./drafts/createKeepaliveDraft.ts";
import { editOverride, type KeepaliveField, type KeepaliveTarget } from "./keepaliveOverrides.ts";
import { DEFAULT_OUTPUT_TOKENS, outputSourceLabel } from "./outputLimit.ts";

export interface ModelPoolSource {
  load: () => Promise<ModelPoolItem[] | ModelListResponse>;
  setEnabled: (providerId: string, modelId: string, enabled: boolean) => Promise<void>;
  setProviderContextWindow?: (providerId: string, contextWindow: number | null) => Promise<void>;
  setModelContextWindow?: (providerId: string, modelId: string, contextWindow: number | null) => Promise<void>;
  /** `null` takes the limit of the model back. */
  setModelMaxOutput?: (providerId: string, modelId: string, tokens: number | null) => Promise<void>;
  fields: FieldDrafts;
  saving: boolean;
  keepalive: KeepaliveDraft;
  /** `provider/model` of the models that a tier uses. They cannot be switched off. */
  bound: Set<string>;
}

/** A limit in tokens that a provider or a model can have for itself. */
export interface PoolLimit {
  label: string;
  title: string;
  /** What counts while the field is empty. */
  placeholder: string;
  text: () => string;
  commit: (text: string) => void;
}

/** The error of a change to a model, with what to do about it. */
export function modelToggleError(err: unknown): string {
  const raw = rawError(err);
  const code = (err as { codeName?: string } | null)?.codeName ?? raw;
  if (/MODEL_TIER_BOUND/.test(code) || /MODEL_TIER_BOUND/.test(raw))
    return t(
      "A tier uses this model (as its main or second model). Choose another one there first, then switch it off",
    );
  if (/FORBIDDEN/.test(raw)) return t("This device has no right to manage, so it cannot switch models on or off");
  return t("Not changed: {error}", { error: raw.split(/\r?\n/)[0] });
}

export const poolLabel = (model: ModelPoolItem): string => model.display_name || modelLabel(model.model_id);

function groupModels(models: readonly ModelPoolItem[], query: string): Array<[string, ModelPoolItem[]]> {
  const wanted = query.trim().toLowerCase();
  const groups = new Map<string, ModelPoolItem[]>();
  for (const model of models) {
    const names = [model.model_id, model.provider_id, poolLabel(model)];
    if (!names.some((name) => name.toLowerCase().includes(wanted))) continue;
    const group = groups.get(model.provider_id);
    if (group) group.push(model);
    else groups.set(model.provider_id, [model]);
  }
  return [...groups];
}

const keyOf = (model: ModelPoolItem) => JSON.stringify([model.provider_id, model.model_id]);

/** The models of all providers, with the changes that the page has not saved yet. */
export function createModelPool(props: ModelPoolSource) {
  const [answer, setAnswer] = createSignal<ModelListResponse>();
  const [loadError, setLoadError] = createSignal("");
  const [error, setError] = createSignal("");
  const [query, setQuery] = createSignal("");
  const keepalive = createMemo(props.keepalive.preview);
  const items = () => answer()?.items;
  const globalWindow = () => answer()?.global_context_window ?? 256_000;
  const providerWindows = () => answer()?.provider_windows ?? {};
  const groups = createMemo(() => groupModels(items() ?? [], query()));

  const reload = async () => {
    try {
      const next = await props.load();
      setAnswer(Array.isArray(next) ? { items: next } : { ...next, items: next.items ?? [] });
      setLoadError("");
    } catch (reason) {
      setLoadError(errorText(reason));
    }
  };
  createEffect(
    on(
      () => props.saving,
      (saving) => {
        if (!saving) void reload();
      },
    ),
  );
  void props.keepalive.load();

  const isEnabled = (model: ModelPoolItem) => props.fields.read(`enabled:${keyOf(model)}`, model.enabled !== false);
  const isBound = (model: ModelPoolItem) => props.bound.has(`${model.provider_id}/${model.model_id}`);
  const enable = (model: ModelPoolItem, enabled: boolean) => {
    const { provider_id, model_id } = model;
    const save = () => props.setEnabled(provider_id, model_id, enabled);
    const saved = model.enabled !== false;
    props.fields.edit(
      `enabled:${keyOf(model)}`,
      t("{model} on or off", { model: model_id }),
      saved,
      enabled,
      save,
      modelToggleError,
    );
  };

  /** A text that is no limit is explained and stays in its field. */
  const limit = (options: {
    key: string;
    owner: string;
    name: string;
    title: string;
    placeholder: string;
    saved: number | null | undefined;
    parse: (text: string) => TokenInput;
    save: (tokens: number | null) => Promise<void>;
  }): PoolLimit => {
    const { key, owner, title, placeholder, parse, save } = options;
    const label = `${owner} ${options.name}`;
    const saved = options.saved ?? null;
    return {
      label,
      title,
      placeholder,
      text: () => tokenInput(props.fields.read(key, saved)),
      commit: (text) => {
        const parsed = parse(text);
        setError(parsed.ok ? "" : t("{owner}: {error}", { owner, error: parsed.error }));
        if (parsed.ok) props.fields.edit(key, label, saved, parsed.value, () => save(parsed.value), modelToggleError);
      },
    };
  };
  return {
    items,
    query,
    setQuery,
    /** The models that match the query, by provider. */
    groups,
    reload,
    loadError,
    /** What is wrong with the last change. */
    error,
    saving: () => props.saving,
    globalOutput: () => answer()?.global_max_output_tokens ?? DEFAULT_OUTPUT_TOKENS,
    isEnabled,
    isBound,
    enable,
    /** Switches all models of a provider. Those that a tier uses stay on. */
    enableAll: (provider: string, enabled: boolean) => {
      for (const model of items() ?? []) {
        if (model.provider_id !== provider || isEnabled(model) === enabled) continue;
        if (enabled || !isBound(model)) enable(model, enabled);
      }
    },
    providerWindow: (provider: string): PoolLimit | undefined => {
      const save = props.setProviderContextWindow;
      return (
        save &&
        limit({
          key: `provider:${provider}`,
          owner: provider,
          name: t("Context limit for all"),
          title: t("Context limit for all models of the provider (a k at the end is fine, empty = the global one)"),
          placeholder: t("default {value}", { value: formatTokens(globalWindow()) }),
          saved: providerWindows()[provider]?.context_window,
          parse: parseContextWindowInput,
          save: (tokens) => save(provider, tokens),
        })
      );
    },
    modelWindow: (model: ModelPoolItem): PoolLimit | undefined => {
      const { provider_id, model_id } = model;
      const save = props.setModelContextWindow;
      const inherited = providerWindows()[provider_id]?.effective_window ?? globalWindow();
      return (
        save &&
        limit({
          key: `window:${keyOf(model)}`,
          owner: model_id,
          name: t("Context limit"),
          title: t(
            "Context limit of this model alone (a k at the end is fine, empty = as the provider or the global one)",
          ),
          placeholder: t("default {value}", { value: formatTokens(inherited) }),
          saved: model.context_window_override,
          parse: parseContextWindowInput,
          save: (tokens) => save(provider_id, model_id, tokens),
        })
      );
    },
    modelOutput: (model: ModelPoolItem): PoolLimit | undefined => {
      const { provider_id, model_id } = model;
      const save = props.setModelMaxOutput;
      const now = formatTokens(model.max_output_tokens);
      const fallback = model.max_output_override == null ? t("the current source") : t("the known or global limit");
      return (
        save &&
        limit({
          key: `output:${keyOf(model)}`,
          owner: model_id,
          name: t("Output limit"),
          title: t(
            "Output limit of this model alone (a k at the end is fine, empty = {fallback}). Now {limit}, from: {source}",
            { fallback, limit: now, source: outputSourceLabel(model.max_output_source) },
          ),
          placeholder: t("output {value}", { value: now }),
          saved: model.max_output_override,
          parse: parseOutputLimitInput,
          save: (tokens) => save(provider_id, model_id, tokens),
        })
      );
    },
    /** The keep-alive settings with the unsaved changes, once they can be edited. */
    keepalive: () => (props.keepalive.canSave() ? keepalive() : undefined),
    editKeepalive: (field: KeepaliveField, target: KeepaliveTarget, text: string) => {
      const config = keepalive();
      if (!config || props.saving) return;
      const edited = editOverride(config, field, target, text);
      setError(edited.ok ? "" : t("{owner}: {error}", { owner: target.model ?? target.provider, error: edited.error }));
      if (edited.ok && edited.config !== config) props.keepalive.editOverrides(edited.config);
    },
  };
}

export type ModelPoolState = ReturnType<typeof createModelPool>;
