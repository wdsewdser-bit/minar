import { createEffect, createMemo, createResource, createSignal, on } from "solid-js";
import { t } from "../../../i18n/translate.ts";
import type { SettingsSection } from "../settingsIndex.ts";

/** Features that one session sets for itself. */
export type SessionOverrides = {
  enable_mistake_notes?: boolean;
  enable_subagents?: boolean;
  enable_claude_in_turn_handoff?: boolean;
  enable_skeletal_handoff?: boolean;
};

export interface SessionOverrideSource {
  section: SettingsSection;
  /** The open session. */
  session?: { id: string; title: string; editable: boolean };
  loadSessionOverrides?: (id: string) => Promise<SessionOverrides>;
  saveSessionOverrides?: (id: string, patch: SessionOverrides) => Promise<void>;
}

/** What the server uses where a session has no value of its own. */
const STANDARD: SessionOverrides = { enable_subagents: true };

/** The features of the open session where they differ from those of the machine. */
export function createSessionOverrideDraft(props: SessionOverrideSource) {
  const [saved, { mutate, refetch }] = createResource(
    () => props.section === "advanced" && props.loadSessionOverrides && props.session?.id,
    async (id): Promise<{ id: string; flags?: SessionOverrides }> => {
      try {
        return { id, flags: await props.loadSessionOverrides!(id) };
      } catch {
        return { id };
      }
    },
  );
  const [changes, setChanges] = createSignal<SessionOverrides>({});
  const sessionId = createMemo(() => props.session?.id);
  createEffect(on(sessionId, () => setChanges({}), { defer: true }));

  const dirty = () => Object.keys(changes()).length > 0;
  const edit = (patch: SessionOverrides) => {
    const next = { ...changes(), ...patch };
    const before = { ...STANDARD, ...saved()?.flags };
    for (const key of Object.keys(next) as (keyof SessionOverrides)[])
      if (next[key] === (before[key] ?? false)) delete next[key];
    setChanges(next);
  };
  const saveItems = () => {
    const { session } = props;
    const patch = changes();
    if (!session || !dirty()) return [];
    const run = async () => {
      if (!session.editable || !props.saveSessionOverrides)
        throw new Error(t("The settings of this session cannot be saved"));
      await props.saveSessionOverrides(session.id, patch);
      if (session.id !== sessionId()) return;
      mutate((value) => (value?.id === session.id ? { ...value, flags: { ...value.flags, ...patch } } : value));
      setChanges({});
    };
    return [{ key: "session", label: t("Settings of this session"), run }];
  };
  return {
    session: () => props.session,
    loading: () => saved.loading,
    failed: () => !saved.loading && !!saved() && !saved()!.flags,
    retry: () => void refetch(),
    /** Unknown until they are read. */
    flags: () => {
      const value = saved();
      return !saved.loading && value?.flags && value.id === sessionId()
        ? { ...STANDARD, ...value.flags, ...changes() }
        : undefined;
    },
    edit,
    dirtyLabels: () => (dirty() ? [t("Settings of this session")] : []),
    saveItems,
    discard: () => setChanges({}),
  };
}

export type SessionOverrideDraft = ReturnType<typeof createSessionOverrideDraft>;
