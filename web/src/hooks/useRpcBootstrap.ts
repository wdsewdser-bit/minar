import { createEffect, createMemo, createSignal, onCleanup } from "solid-js";
import type { SafeRpc } from "../appRpc.ts";
import type { DecisionSettings } from "../decisionCore.ts";
import { adjustTimelineScroll } from "../followScroll.ts";
import { revealNearSlots } from "../Messages.tsx";
import { type ProviderStatus, providerAvailability } from "../providerCore.ts";
import { type HarnessRpcClient, readArchivedSession, readOlderTimeline, refreshProviderCatalog } from "../rpc.tsx";
import type { StateAction } from "../state.tsx";
import type {
  AppState,
  AutoMakefunSettings,
  FeaturePreset,
  HarnessFeatures,
  SessionView,
  Tier,
  UltraDefaultTiers,
} from "../types.ts";
import { visibleTimer } from "../visibility.ts";

export function useRpcBootstrap(opts: {
  client: HarnessRpcClient;
  safeRpc: SafeRpc;
  state: () => AppState;
  dispatch: (action: StateAction) => void;
  ready: () => boolean;
  activeSession: () => SessionView | null;
  timelineContainer: () => HTMLDivElement | undefined;
}) {
  const [providers, setProviders] = createSignal<ProviderStatus[]>([]);
  const [catalogState, setCatalogState] = createSignal<"pending" | "loaded" | "unknown">("pending");
  const [autoMakefun, setAutoMakefun] = createSignal<AutoMakefunSettings>();
  const [ultraDefaultTiers, setUltraDefaultTiers] = createSignal<UltraDefaultTiers>();
  const [globalContextWindow, setGlobalContextWindow] = createSignal<number>(256_000);
  const [globalMaxOutputTokens, setGlobalMaxOutputTokens] = createSignal<number | null>(null);
  const [autoConfig, setAutoConfig] = createSignal<DecisionSettings>();
  const [timelineEnabled, setTimelineEnabled] = createSignal(false);
  const [timelineFailed, setTimelineFailed] = createSignal(false);
  const [loadedTimeline, setLoadedTimeline] = createSignal<string | null>(null);
  const [openedArchive, setOpenedArchive] = createSignal<string | null>(null);
  const [olderLoading, setOlderLoading] = createSignal(false);

  const providerStatus = (id: string) => providers().find((p) => p.provider_id === id);
  const providerReady = (id: string) => providerAvailability(providerStatus(id)) === "ready";
  const providerUnavailable = (id: string) => {
    const provider = providerStatus(id);
    return provider ? providerAvailability(provider) === "unavailable" : catalogState() === "loaded";
  };
  const tierReady = (tier: Tier) => {
    const t = opts.state().tiers.find((item) => item.tier === tier);
    return (
      !!t &&
      (providerReady(t.primary.provider_id) ||
        (providerUnavailable(t.primary.provider_id) && !!t.fallback && providerReady(t.fallback.provider_id)))
    );
  };

  const catalogTargets: Parameters<typeof refreshProviderCatalog>[1] = {
    onProviders: setProviders,
    onTiers: (tiers, availableModels) => opts.dispatch({ type: "tiers.updated", tiers, availableModels }),
    onCatalogSettled: (loaded) =>
      setCatalogState((previous) => (loaded ? "loaded" : previous === "pending" ? "unknown" : previous)),
  };
  const refreshProviders = () => refreshProviderCatalog(opts.client, catalogTargets);

  const providersUnchecked = createMemo(() => providers().some((p) => providerAvailability(p) === "checking"));
  const [checkWaitExpired, setCheckWaitExpired] = createSignal(false);
  createEffect(() => {
    setCheckWaitExpired(false);
    if (!opts.ready() || !providersUnchecked()) return;
    const timer = setTimeout(() => setCheckWaitExpired(true), 30_000);
    onCleanup(() => clearTimeout(timer));
  });

  let providerRechecks = 0;
  createEffect(() => {
    if (!opts.ready() || !providers().some((p) => providerAvailability(p) === "checking")) {
      providerRechecks = 0;
      return;
    }
    if (providerRechecks++ >= 20) return;
    onCleanup(visibleTimer(() => void opts.safeRpc(refreshProviders), 1500, true));
  });

  createEffect(() => {
    if (opts.ready()) {
      void opts.client
        .call<DecisionSettings>("decision.get", {})
        .then(setAutoConfig)
        .catch(() => {});
    }
  });

  const loadMachineFeatures = async (connection = opts.client.initResult) => {
    const featRes = await opts.client.call<{
      features: HarnessFeatures;
      active_preset?: FeaturePreset;
      auto_makefun?: AutoMakefunSettings;
      ultra_default_tiers?: UltraDefaultTiers;
      global_context_window?: number;
      default_max_output_tokens?: number | null;
    }>("features.get", { scope: "machine" });
    if (connection !== opts.client.initResult) return;
    setAutoMakefun(featRes.auto_makefun);
    setUltraDefaultTiers(featRes.ultra_default_tiers);
    if (typeof featRes?.global_context_window === "number") {
      setGlobalContextWindow(featRes.global_context_window);
    }
    if (typeof featRes?.default_max_output_tokens === "number" || featRes?.default_max_output_tokens === null) {
      setGlobalMaxOutputTokens(featRes.default_max_output_tokens ?? null);
    }
    if (featRes?.features) {
      opts.dispatch({
        type: "features.updated",
        features: featRes.features,
        activePreset: featRes.active_preset ?? null,
      });
    }
  };

  const timelineTarget = createMemo(() => {
    const id = opts.state().activeSessionId;
    if (!id || !opts.state().sessions[id]) return null;
    return opts.state().sessions[id].archived ? null : id;
  });

  createEffect(() => {
    if (!timelineEnabled()) return;
    const target = timelineTarget();
    setTimelineFailed(false);
    const connection = opts.client.initResult;
    void opts
      .safeRpc(() => opts.client.setTimelineSession(target))
      .then((result) => {
        if (connection !== opts.client.initResult || target !== timelineTarget()) return;
        setLoadedTimeline(target);
        if (!result.ok) setTimelineFailed(true);
      });
  });

  const archiveTarget = createMemo(() => {
    const id = openedArchive();
    return id && opts.state().activeSessionId === id && opts.state().sessions[id]?.archived ? id : null;
  });

  createEffect(() => {
    const id = archiveTarget();
    if (!id || !timelineEnabled()) return;
    let cancelled = false;
    const connection = opts.client.initResult;
    onCleanup(() => {
      cancelled = true;
    });
    void opts
      .safeRpc(() =>
        readArchivedSession(
          opts.client,
          id,
          () => !cancelled && connection === opts.client.initResult,
          (events) => opts.dispatch({ type: "session.history_loaded", sessionId: id, events }),
        ),
      )
      .then(() => {
        if (!cancelled) setLoadedTimeline(id);
      });
  });

  const historyLoading = () => {
    const id = opts.state().activeSessionId;
    return !!id && loadedTimeline() !== id && (timelineTarget() === id || archiveTarget() === id);
  };

  const captureTimelineAnchor = (container: HTMLElement): { el: HTMLElement; offset: number } | null => {
    const viewTop = container.getBoundingClientRect().top;
    const slots = container.querySelectorAll<HTMLElement>(".msg-slot");
    let fallback: { el: HTMLElement; offset: number } | null = null;
    for (const slot of slots) {
      const rect = slot.getBoundingClientRect();
      if (rect.height <= 0) continue;
      const offset = rect.top - viewTop;
      if (!fallback) fallback = { el: slot, offset };
      if (rect.bottom > viewTop + 1) return { el: slot, offset };
    }
    return fallback;
  };

  const loadOlderHistory = async () => {
    const session = opts.activeSession();
    const connection = opts.client.initResult;
    const before = session?.historyBeforeSeq;
    const container = opts.timelineContainer();
    if (!connection || !session || !before || !container || olderLoading() || historyLoading()) return;
    const id = session.session_id;
    const stillOpen = () =>
      connection === opts.client.initResult &&
      timelineTarget() === id &&
      opts.state().sessions[id]?.historyBeforeSeq === before &&
      container === opts.timelineContainer();
    setOlderLoading(true);
    try {
      const result = await opts.safeRpc(() => readOlderTimeline(opts.client, id, before, stillOpen));
      if (!result.ok || !result.value || !stillOpen()) return;
      const anchor = captureTimelineAnchor(container);
      const { scrollHeight, scrollTop } = container;
      opts.dispatch({ type: "session.history_prepended", sessionId: id, before, ...result.value });
      const alignToAnchor = () => {
        if (anchor && anchor.el.isConnected) {
          const currentOffset = anchor.el.getBoundingClientRect().top - container.getBoundingClientRect().top;
          const delta = currentOffset - anchor.offset;
          adjustTimelineScroll(container, Math.max(0, container.scrollTop + delta), { unfollow: true });
          return;
        }
        adjustTimelineScroll(container, Math.max(0, scrollTop + (container.scrollHeight - scrollHeight)), {
          unfollow: true,
        });
      };
      alignToAnchor();
      if (revealNearSlots(container) > 0) {
        alignToAnchor();
      }
    } finally {
      setOlderLoading(false);
    }
  };

  return {
    providers,
    catalogState,
    setCatalogState,
    checkWaitExpired,
    providerStatus,
    providerReady,
    providerUnavailable,
    tierReady,
    catalogTargets,
    refreshProviders,
    autoMakefun,
    setAutoMakefun,
    ultraDefaultTiers,
    setUltraDefaultTiers,
    globalContextWindow,
    setGlobalContextWindow,
    globalMaxOutputTokens,
    setGlobalMaxOutputTokens,
    autoConfig,
    setAutoConfig,
    loadMachineFeatures,
    timelineEnabled,
    setTimelineEnabled,
    timelineFailed,
    setTimelineFailed,
    openedArchive,
    setOpenedArchive,
    historyLoading,
    olderLoading,
    loadOlderHistory,
  };
}
