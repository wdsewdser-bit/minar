import { createEffect, createSignal } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { omitKey } from "../../lib/record.ts";
import type { AppState, SessionView, Tier, TierBindingTarget } from "../../types.ts";
import { isChoiceOverrideActive, type SessionChoiceOverride } from "./choiceOverride.ts";
import type { UpdateSession } from "./sessionUpdate.ts";

/** Which model and tier the open session uses, and the way to change its settings. */
export function createSessionChoice(deps: {
  state: () => AppState;
  activeSession: () => SessionView | null;
  tierReady: (tier: Tier) => boolean;
  providerReady: (id: string) => boolean;
  providerUnavailable: (id: string) => boolean;
  updateSession: UpdateSession;
  readUsageSoon: () => void;
  setActionFeedback: (message: string) => void;
}) {
  const { state, activeSession, tierReady } = deps;
  const [updatingSession, setUpdatingSession] = createSignal(false);
  /** Models that the server confirmed and whose event has not arrived yet, by session. */
  const [choices, setChoices] = createSignal<Record<string, SessionChoiceOverride>>({});
  createEffect(() => {
    const s = activeSession();
    if (!s) return;
    const override = choices()[s.session_id];
    if (override && !isChoiceOverrideActive(override, s.lastSeq)) {
      setChoices((prev) => omitKey(prev, s.session_id));
    }
  });

  const defaultBaselineTier = (): Tier =>
    state().tiers.find((t) => t.tier === "med" && tierReady(t.tier))?.tier ??
    state().tiers.find((t) => tierReady(t.tier))?.tier ??
    "low";

  const currentTarget = (): TierBindingTarget => {
    const s = activeSession();
    const override = choices()[s?.session_id ?? ""];
    if (isChoiceOverrideActive(override, s?.lastSeq)) return override.target;
    if (s?.explicitModel) {
      const slash = s.explicitModel.indexOf("/");
      return {
        provider_id: s.explicitModel.slice(0, slash),
        model_id: s.explicitModel.slice(slash + 1),
        default_thinking: s.thinking ?? "off",
      };
    }
    const binding =
      state().tiers.find((t) => t.tier === (s?.baselineTier ?? defaultBaselineTier())) ?? state().tiers[0];
    if (
      binding?.fallback &&
      deps.providerUnavailable(binding.primary.provider_id) &&
      deps.providerReady(binding.fallback.provider_id)
    ) {
      return { ...binding.fallback, default_thinking: s?.thinking ?? binding.fallback.default_thinking };
    }
    const target = binding?.primary ?? { provider_id: "", model_id: "", default_thinking: "off" as const };
    return { ...target, default_thinking: s?.thinking ?? target.default_thinking };
  };

  /** `target` is the model that the change leads to, shown until its event arrives. */
  const changeSession = async (patch: Record<string, unknown>, target?: TierBindingTarget) => {
    const s = activeSession();
    if (!s || updatingSession()) return;
    setUpdatingSession(true);
    try {
      const res = await deps.updateSession(s, patch);
      if (!res.ok) return;
      if (!Object.hasOwn(patch, "ultra")) {
        setChoices((prev) =>
          target ? { ...prev, [s.session_id]: { target, seq: res.value.seq } } : omitKey(prev, s.session_id),
        );
      }
      deps.readUsageSoon();
      deps.setActionFeedback(t("The session was updated"));
    } finally {
      setUpdatingSession(false);
    }
  };

  return {
    currentTarget,
    defaultBaselineTier,
    changeSession,
    updatingSession,
    purgeChoiceCache: (sid: string) => setChoices((prev) => omitKey(prev, sid)),
  };
}
