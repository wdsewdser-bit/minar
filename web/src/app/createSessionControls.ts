import type { createComposerSubmit } from "../features/composer/createComposerSubmit.ts";
import { thinkingLabel } from "../features/models/modelLabels.ts";
import { displayTarget, modelLabel, restoreThinking } from "../features/providers/providerStatus.ts";
import type { createSessionChoice } from "../features/sessions/createSessionChoice.ts";
import type { SettingsSection } from "../features/settings/settingsIndex.ts";
import type { createUsagePolling } from "../features/usage/createUsagePolling.ts";
import { t } from "../i18n/translate.ts";
import type { HarnessRpcClient } from "../rpc/client.ts";
import type { SafeRpc } from "../rpc/safeRpc.ts";
import type { AppState, SessionView, ThinkingLevel, Tier, TierBindingTarget } from "../types.ts";
import type { createRpcBootstrap } from "./createRpcBootstrap.ts";

/** What the model, tier and permission controls of the open session show and do. Values are getters: a control follows only what it reads. */
export function createSessionControls(deps: {
  client: HarnessRpcClient;
  safeRpc: SafeRpc;
  state: () => AppState;
  ready: () => boolean;
  running: () => boolean;
  activeSession: () => SessionView | null;
  bootstrap: ReturnType<typeof createRpcBootstrap>;
  choice: ReturnType<typeof createSessionChoice>;
  composer: Pick<ReturnType<typeof createComposerSubmit>, "delivery" | "setDelivery">;
  currentProvider: ReturnType<typeof createUsagePolling>["currentProvider"];
  openSettings: (section: SettingsSection) => void;
}) {
  const {
    client,
    safeRpc,
    state,
    ready,
    running,
    activeSession,
    bootstrap,
    choice,
    composer,
    currentProvider,
    openSettings,
  } = deps;
  const shortModel = (id: string) =>
    modelLabel(id, state().availableModels, choice.currentTarget().provider_id).replace(/\s\(.*\)$/, "");
  const selection = () =>
    activeSession()?.autoTierSelection ?? {
      tier_auto: false,
      effort_auto: false,
      baseline_tier: activeSession()?.baselineTier ?? "med",
      baseline_effort: activeSession()?.thinking ?? "medium",
    };
  const mobileSummary = () => {
    const s = activeSession();
    if (!s) return t("No session chosen");
    const target = choice.currentTarget();
    const tier =
      bootstrap.autoConfig()?.auto_tier && bootstrap.autoConfig()?.auto_tier_mode === "tier" && selection().tier_auto
        ? t("Automatic")
        : s.baselineTier;
    return t("{tier} · {model} · effort: {effort}", {
      tier,
      model: target.model_id ? shortModel(target.model_id) : t("no model chosen"),
      effort:
        selection().effort_auto && bootstrap.autoConfig()?.auto_tier
          ? t("Automatic")
          : thinkingLabel(target.default_thinking),
    });
  };

  const tierAutoMode = () => !!bootstrap.autoConfig()?.auto_tier && bootstrap.autoConfig()?.auto_tier_mode === "tier";
  const effortAutoMode = () =>
    !!bootstrap.autoConfig()?.auto_tier && (bootstrap.autoConfig()?.auto_tier_mode ?? "effort") === "effort";
  const targetInvalid = () =>
    currentProvider()?.selection_status === "provider_deleted" ||
    choice.currentTarget().selection_status === "provider_deleted";

  const controls = {
    get hasSession() {
      return !!activeSession();
    },
    get tiers() {
      return state().tiers;
    },
    tierReady: (t: string) => bootstrap.tierReady(t as Tier),
    get baselineTier() {
      return activeSession()?.baselineTier;
    },
    get autoConfig() {
      return bootstrap.autoConfig();
    },
    get selection() {
      return selection();
    },
    get target() {
      return choice.currentTarget();
    },
    get providers() {
      return bootstrap.providers();
    },
    get pool() {
      return state().availableModels;
    },
    get updating() {
      return choice.updatingSession();
    },
    get running() {
      return running();
    },
    get policyId() {
      return activeSession()?.policyId;
    },
    get delivery() {
      return composer.delivery();
    },
    onTier: (v: string) =>
      void (v === "auto"
        ? choice.changeSession({ auto_tier_selection: { ...selection(), tier_auto: true } })
        : choice.changeSession({ baseline_tier: v, explicit_model: null, thinking: null })),
    onModel: (picked: TierBindingTarget) => {
      const key = picked.provider_id + "/" + picked.model_id;
      const t = restoreThinking(
        picked,
        activeSession()?.thinkingByModel?.[key],
        bootstrap.providers().find((p) => p.provider_id === picked.provider_id),
        state().availableModels,
      );
      void choice.changeSession({ explicit_model: key, thinking: t.default_thinking }, t);
    },
    onAutoThinking: () => void choice.changeSession({ auto_tier_selection: { ...selection(), effort_auto: true } }),
    onBaseline: (v: string) => {
      const s = selection();
      void choice.changeSession({
        auto_tier_selection: {
          ...s,
          ...(bootstrap.autoConfig()?.auto_tier_mode === "tier" ? { baseline_tier: v } : { baseline_effort: v }),
        },
      });
    },
    onPolicy: (v: string) => void choice.changeSession({ policy_id: v }),
    onDelivery: composer.setDelivery,
    onRecheck: async (id: string) => {
      await safeRpc(() => client.call("provider.check", { provider_id: id }));
      await safeRpc(bootstrap.refreshProviders);
    },
    onConfigure: () => openSettings("providers"),
  };

  const pill = {
    get target() {
      return choice.currentTarget();
    },
    get providers() {
      return bootstrap.providers();
    },
    get pool() {
      return state().availableModels;
    },
    get tiers() {
      return state().tiers;
    },
    tierReady: (t: string) => bootstrap.tierReady(t as Tier),
    get tierValue() {
      return activeSession()?.baselineTier;
    },
    get tierAuto() {
      return tierAutoMode() && selection().tier_auto;
    },
    get tierAutoEnabled() {
      return tierAutoMode();
    },
    get thinkingAuto() {
      return effortAutoMode() && selection().effort_auto;
    },
    get thinkingAutoEnabled() {
      return effortAutoMode();
    },
    get thinkingBaseline() {
      return selection().baseline_effort;
    },
    get disabled() {
      return !ready() || choice.updatingSession() || running() || !activeSession();
    },
    get invalid() {
      return targetInvalid();
    },
    get summary() {
      return mobileSummary();
    },
    onModel: controls.onModel,
    onThinking: (level: ThinkingLevel) => {
      const raw = choice.currentTarget();
      const t = displayTarget(
        raw,
        bootstrap.providers().find((p) => p.provider_id === raw.provider_id),
      );
      const explicit =
        level === "persistent" || t.model_id !== raw.model_id
          ? { explicit_model: t.provider_id + "/" + t.model_id }
          : {};
      void choice.changeSession(
        {
          ...explicit,
          thinking: level,
          ...(selection().effort_auto ? { auto_tier_selection: { ...selection(), effort_auto: false } } : {}),
        },
        { ...t, default_thinking: level },
      );
    },
    onAutoThinking: controls.onAutoThinking,
    onTier: controls.onTier,
    onRecheck: controls.onRecheck,
    onManageModels: () => openSettings("tiers"),
    onConfigure: () => openSettings("providers"),
  };

  return { shortModel, targetInvalid, controls, pill };
}
