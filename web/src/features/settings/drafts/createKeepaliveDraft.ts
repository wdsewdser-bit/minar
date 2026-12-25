import { t } from "../../../i18n/translate.ts";
import type { CacheKeepaliveConfig } from "../../../rpc/wire.ts";
import { formatDurationInput, mergeKeepalive, parseDurationInput } from "../../usage/cacheKeepalive.ts";
import { createSettingsDraft } from "./createSettingsDraft.ts";

export interface KeepaliveSource {
  loadCacheKeepalive?: () => Promise<CacheKeepaliveConfig>;
  saveCacheKeepalive?: (config: CacheKeepaliveConfig) => Promise<CacheKeepaliveConfig>;
}

/** How long an idle session keeps its prompt cache alive. */
export function createKeepaliveDraft(props: KeepaliveSource) {
  const fromConfig = (c: CacheKeepaliveConfig) => ({
    config: c,
    interval: formatDurationInput(c.keepalive_interval_secs),
    overrides: JSON.stringify(
      {
        providers: c.providers,
        models: c.models,
        provider_keepalive_intervals: c.provider_keepalive_intervals ?? {},
        model_keepalive_intervals: c.model_keepalive_intervals ?? {},
        provider_max_idle_keepalives: c.provider_max_idle_keepalives,
        model_max_idle_keepalives: c.model_max_idle_keepalives,
      },
      null,
      2,
    ),
  });
  const state = createSettingsDraft({
    key: "keepalive",
    label: t("Keep the prompt cache warm"),
    canSave: () => !!props.saveCacheKeepalive,
    fields: [
      [t("Keep warm while idle"), (d) => d.config.enabled],
      [t("Limit for the main session"), (d) => d.config.max_idle_keepalives],
      [t("Limit for each subagent"), (d) => d.config.subagent_max_idle_keepalives],
      [t("Global keep-warm interval"), (d) => d.interval],
      [t("TTL, interval and count for single providers and models (JSON)"), (d) => d.overrides],
    ],
    load: () => props.loadCacheKeepalive?.().then(fromConfig),
    persist: async (draft, saved) => {
      const parsed = parseDurationInput(draft.interval, { min: 30, max: 604799 });
      if (!parsed.ok) throw new Error(parsed.error);
      const latest = await props.loadCacheKeepalive!();
      const config = mergeKeepalive(
        latest,
        saved.config,
        draft.config,
        draft.overrides === saved.overrides ? undefined : draft.overrides,
      );
      if (draft.interval !== saved.interval) config.keepalive_interval_secs = parsed.value;
      return fromConfig(await props.saveCacheKeepalive!(config));
    },
  });
  // The model pool and the JSON editor edit the same override maps.
  const preview = () => {
    const [draft, saved] = [state.draft(), state.baseline()];
    if (!draft || !saved) return;
    try {
      return mergeKeepalive(draft.config, saved.config, draft.config, draft.overrides);
    } catch {
      return undefined;
    } // Invalid JSON is reported by the form on save.
  };
  const editOverrides = (config: CacheKeepaliveConfig) => state.edit({ overrides: fromConfig(config).overrides });
  return { ...state, available: () => !!props.loadCacheKeepalive, preview, editOverrides };
}

export type KeepaliveDraft = ReturnType<typeof createKeepaliveDraft>;
