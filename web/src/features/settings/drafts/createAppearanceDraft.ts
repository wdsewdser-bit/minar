import { createEffect, createSignal, onCleanup } from "solid-js";
import type { Language } from "../../../i18n/translate.ts";
import { t } from "../../../i18n/translate.ts";
import {
  type AccentPref,
  accentPref,
  languagePref,
  notifyPref,
  previewAppearance,
  type SkinPref,
  setAccentPref,
  setLanguagePref,
  setNotifyPref,
  setShowTimePref,
  setSkinPref,
  setThemePref,
  showTimePref,
  skinPref,
  type ThemePref,
  themePref,
} from "../../../lib/prefs.ts";

export interface AppearanceState {
  language: Language;
  theme: ThemePref;
  skin: SkinPref;
  accent: AccentPref;
  time: boolean;
  notify: boolean;
  /** Whether unsent text is kept in this browser. */
  local: boolean;
}

export interface AppearanceSource {
  localDrafts?: { enabled: boolean; set: (enabled: boolean) => void };
}

const readPermission = () => (typeof Notification === "undefined" ? "unsupported" : Notification.permission);

/** How the page looks and notifies on this device. The look is a preview until it is saved. */
export function createAppearanceDraft(props: AppearanceSource, externalTheme = false) {
  const saved = (): AppearanceState => ({
    language: languagePref(),
    theme: themePref(),
    skin: skinPref(),
    accent: accentPref(),
    time: showTimePref(),
    notify: notifyPref(),
    local: props.localDrafts?.enabled ?? false,
  });
  const [draft, setDraft] = createSignal<AppearanceState>();
  const current = () => draft() ?? saved();
  const dirty = () => JSON.stringify(current()) !== JSON.stringify(saved());
  if (!externalTheme) {
    createEffect(() => previewAppearance(draft()));
    onCleanup(() => previewAppearance());
  }

  const [permission, setPermission] = createSignal(readPermission());
  const askPermission = async () => {
    try {
      if (readPermission() === "default") await Notification.requestPermission();
    } catch {
      // The permission itself tells how it ended.
    }
    setPermission(readPermission());
  };

  const saveItems = () => {
    const next = draft();
    if (!next || !dirty()) return [];
    const run = async () => {
      setLanguagePref(next.language);
      if (!externalTheme) {
        setThemePref(next.theme);
        setAccentPref(next.accent);
        setSkinPref(next.skin);
      }
      setShowTimePref(next.time);
      if (next.local !== saved().local) props.localDrafts?.set(next.local);
      const ask = next.notify && !notifyPref();
      setNotifyPref(next.notify);
      if (ask) await askPermission();
      setDraft((now) => (now === next ? undefined : now));
    };
    return [{ key: "appearance", label: t("Appearance and notifications"), run }];
  };
  return {
    current,
    edit: (patch: Partial<AppearanceState>) => setDraft({ ...current(), ...patch }),
    /** Whether the browser lets this page notify. */
    permission,
    canKeepDrafts: () => !!props.localDrafts,
    dirtyLabels: () => (dirty() ? [t("Appearance and notifications")] : []),
    saveItems,
    discard: () => setDraft(undefined),
  };
}

export type AppearanceDraft = ReturnType<typeof createAppearanceDraft>;
