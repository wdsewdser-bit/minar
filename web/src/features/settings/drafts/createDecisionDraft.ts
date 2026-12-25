import { createMemo, createSignal, onMount } from "solid-js";
import { confirmDialog } from "../../../components/ConfirmDialog.tsx";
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
          ? "当前服务暂不支持智能选档决策设置"
          : "智能决策设置读取失败：" + errorText(reason),
      );
    } finally {
      setLoading(false);
    }
  };
  onMount(() => void load());

  const dirtyLabels = createMemo(() => {
    const [next, before] = [draft(), saved()];
    if (!next || !before) return [];
    return [...changedDecisionLabels(next, before), ...(newKeys().trim() ? ["决策 API 密钥"] : [])];
  });
  const refresh = async () => {
    const lose = () =>
      confirmDialog({
        title: "放弃未保存的改动？",
        text: "智能决策设置有未保存的改动，刷新会用服务端配置覆盖草稿。",
        confirm: "放弃并刷新",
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
    const describeError = () => "保存失败，请检查连接或改用环境变量引用";
    return [{ key: "decision", label: dirtyLabels().join("、"), run, describeError }];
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
