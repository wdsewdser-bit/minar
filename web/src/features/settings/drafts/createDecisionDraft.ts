import { createMemo, createSignal, onMount } from "solid-js";
import { confirmDialog } from "../../../components/ConfirmDialog.tsx";
import { t } from "../../../i18n/translate.ts";
import { errorText } from "../../../lib/errors.ts";
import type { DecisionSettings } from "../../../rpc/wire.ts";
import { isMethodUnsupported } from "../../../state/selectors.ts";
import { changedDecisionLabels, decisionPatch } from "../cards/decision.ts";
import { saveWithSecret } from "../settingsSave.ts";

export interface DecisionSource {
  loadDecision?: () => Promise<DecisionSettings>;
  saveDecision?: (config: Partial<DecisionSettings>, key?: string) => Promise<DecisionSettings>;
  deleteDecisionKey?: (keyId: string) => Promise<DecisionSettings>;
  advertisedMethods?: string[];
  unsupportedMethods: Record<string, boolean>;
}

/** The decision service: who picks the tier, continues a turn that stopped early, and prefetches. */
export function createDecisionDraft(props: DecisionSource) {
  const [saved, setSaved] = createSignal<DecisionSettings>();
  const [draft, setDraft] = createSignal<DecisionSettings>();
  const [newKeys, setNewKeys] = createSignal("");
  const [error, setError] = createSignal("");
  const [loading, setLoading] = createSignal(false);

  const load = async () => {
    if (!props.loadDecision) return;
    setLoading(true);
    try {
      const settings = await props.loadDecision();
      setSaved(settings);
      setDraft(settings);
      setError("");
    } catch (reason) {
      setError(
        isMethodUnsupported(props.advertisedMethods ?? [], props.unsupportedMethods, "decision.get")
          ? t("This server has no settings for automatic decisions")
          : t("The settings of the automatic decisions could not be read: {error}", { error: errorText(reason) }),
      );
    } finally {
      setLoading(false);
    }
  };
  onMount(() => void load());

  const dirtyLabels = createMemo(() => {
    const [next, before] = [draft(), saved()];
    if (!next || !before) return [];
    return [...changedDecisionLabels(next, before), ...(newKeys().trim() ? [t("Keys of the decision API")] : [])];
  });
  const refresh = async () => {
    const lose = () =>
      confirmDialog({
        title: t("Discard the unsaved changes?"),
        text: t(
          "The settings of the automatic decisions have unsaved changes. Refreshing replaces them with the settings of the server.",
        ),
        confirm: t("Discard and refresh"),
      });
    if (dirtyLabels().length && !(await lose())) return;
    setNewKeys("");
    await load();
  };
  const saveItems = () => {
    const [submitted, secret, save] = [draft(), newKeys(), props.saveDecision];
    if (!submitted || !save || !dirtyLabels().length) return [];
    const run = async () => {
      const settings = await saveWithSecret(secret, (key) => save(decisionPatch(submitted), key), setNewKeys);
      setSaved(settings);
      setDraft((current) => (current === submitted ? settings : current));
    };
    // The reason may name the key.
    const describeError = () =>
      t("Not saved. Check the connection, or use the name of an environment variable instead");
    return [{ key: "decision", label: dirtyLabels().join(t(", ")), run, describeError }];
  };
  const deleteKey = async (keyId: string) => {
    const next = await props.deleteDecisionKey!(keyId);
    setSaved(next);
    const { keys, saved_keys, environment_keys, configured, reason } = next;
    setDraft((now) => (now ? { ...now, keys, saved_keys, environment_keys, configured, reason } : next));
  };
  return {
    available: () => !!props.loadDecision,
    settings: draft,
    edit: (patch: Partial<DecisionSettings>) => setDraft((now) => now && { ...now, ...patch }),
    /** Keys that were typed and not saved yet, one per line. */
    newKeys,
    setNewKeys,
    canDeleteKeys: () => !!props.deleteDecisionKey,
    deleteKey,
    error,
    loading,
    refresh,
    dirtyLabels,
    saveItems,
    discard: () => {
      setDraft(saved());
      setNewKeys("");
    },
  };
}

export type DecisionDraft = ReturnType<typeof createDecisionDraft>;
