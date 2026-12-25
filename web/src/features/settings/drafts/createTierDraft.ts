import { createEffect, createMemo, createSignal, onCleanup } from "solid-js";
import { t } from "../../../i18n/translate.ts";
import type { SaveItem } from "../../../lib/fieldDrafts.ts";
import { TIER_LABELS } from "../../../lib/labels.ts";
import { updateTierBinding } from "../../../state/features.ts";
import { isMethodUnsupported } from "../../../state/selectors.ts";
import type { Tier, TierBindingInfo, TierBindingTarget } from "../../../types.ts";
import { TIER_ORDER } from "../featureMeta.ts";

export type TierScope = "machine" | "project";

export interface TierSource {
  tiers: TierBindingInfo[];
  /** The open project. Without one, only the tiers of this machine can be set. */
  workspaceId?: string;
  loadProjectTiers?: (workspaceId: string) => Promise<TierBindingInfo[]>;
  onSaveTier: (scope: TierScope, binding: TierBindingInfo, workspaceId?: string) => Promise<void>;
  advertisedMethods?: string[];
  unsupportedMethods: Record<string, boolean>;
}

type Bindings = Partial<Record<Tier, TierBindingInfo>>;

const SCOPES = [
  ["machine", t("this computer")],
  ["project", t("project")],
] as const;
const ROLES = [
  ["primary", t("main model")],
  ["fallback", t("second model")],
] as const;
const NO_MODEL: TierBindingTarget = { provider_id: "", model_id: "", default_thinking: "off" };

/** Which models a tier uses, on this machine or in the open project only. */
export function createTierDraft(props: TierSource) {
  const [chosen, setScope] = createSignal<TierScope>("machine");
  const scope = (): TierScope => (props.workspaceId ? chosen() : "machine");
  const [projects, setProjects] = createSignal<Record<string, Bindings>>({});
  const [drafts, setDrafts] = createSignal<Record<TierScope, Bindings>>({ machine: {}, project: {} });

  const [projectState, setProjectState] = createSignal<"loading" | "ready" | "error">("loading");
  const [attempt, setAttempt] = createSignal(0);
  createEffect(() => {
    const { workspaceId, loadProjectTiers } = props;
    attempt();
    setProjectState("loading");
    if (scope() !== "project" || !workspaceId || !loadProjectTiers) return;
    let stale = false;
    onCleanup(() => {
      stale = true;
    });
    loadProjectTiers(workspaceId).then(
      (tiers) => {
        if (stale) return;
        setProjects((all) => ({ ...all, [workspaceId]: Object.fromEntries(tiers.map((t) => [t.tier, t])) }));
        setProjectState("ready");
      },
      () => {
        if (!stale) setProjectState("error");
      },
    );
  });

  const saved = (where: TierScope, tier: Tier): TierBindingInfo =>
    (where === "project" ? projects()[props.workspaceId ?? ""]?.[tier] : undefined) ??
    props.tiers.find((t) => t.tier === tier) ?? { tier, primary: NO_MODEL, fallback: null };
  const current = (where: TierScope, tier: Tier) => drafts()[where][tier] ?? saved(where, tier);
  const edit = (tier: Tier, role: "primary" | "fallback", target: TierBindingTarget | null) => {
    const where = scope();
    const next = updateTierBinding([current(where, tier)], tier, role, target)[0];
    setDrafts((all) => ({ ...all, [where]: { ...all[where], [tier]: next } }));
  };

  const changes = createMemo(() =>
    SCOPES.flatMap(([where, name]) =>
      where === "project" && !props.workspaceId
        ? []
        : TIER_ORDER.flatMap((tier) => {
            const next = drafts()[where][tier];
            const before = saved(where, tier);
            const labels = ROLES.filter(
              ([role]) => next && JSON.stringify(next[role] ?? null) !== JSON.stringify(before[role] ?? null),
            ).map(([, role]) => t("{tier} ({where}): {role}", { tier: TIER_LABELS[tier], where: name, role }));
            return next && labels.length ? [{ where, tier, next, labels }] : [];
          }),
    ),
  );
  /** The server cannot save tiers at all. */
  const unsupported = () => isMethodUnsupported(props.advertisedMethods ?? [], props.unsupportedMethods, "tier.set");

  const saveItems = (): SaveItem[] => {
    const { workspaceId } = props;
    if (unsupported()) return [];
    return changes().map(({ where, tier, next, labels }) => ({
      key: `tier:${where}:${tier}`,
      label: labels.join(t(", ")),
      run: async () => {
        await props.onSaveTier(where, next, workspaceId);
        if (where === "project" && workspaceId)
          setProjects((all) => ({ ...all, [workspaceId]: { ...all[workspaceId], [tier]: next } }));
        // Keep a choice that was made while the request was on its way.
        setDrafts((all) =>
          all[where][tier] === next ? { ...all, [where]: { ...all[where], [tier]: undefined } } : all,
        );
      },
    }));
  };

  return {
    scope,
    setScope,
    canChooseProject: () => !!props.workspaceId,
    projectState,
    retryProject: () => setAttempt((n) => n + 1),
    unsupported,
    locked: () => unsupported() || (scope() === "project" && projectState() !== "ready"),
    binding: (tier: Tier) => current(scope(), tier),
    edit,
    dirtyLabels: () => changes().flatMap(({ labels }) => labels),
    saveItems,
    discard: () => setDrafts({ machine: {}, project: {} }),
  };
}

export type TierDraft = ReturnType<typeof createTierDraft>;
