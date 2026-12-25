import { createSignal } from "solid-js";
import { t } from "../../../i18n/translate.ts";
import type { UltraDefaultTiers } from "../../../types.ts";
import { ULTRA_ROLES } from "../featureMeta.ts";

export interface UltraSource {
  ultraDefaultTiers?: UltraDefaultTiers;
  onSaveUltraDefaultTiers?: (tiers: UltraDefaultTiers) => Promise<void>;
}

/** The tier that each role of an Ultra session starts with. */
export function createUltraDraft(props: UltraSource) {
  const [draft, setDraft] = createSignal<UltraDefaultTiers>();
  const tiers = () => draft() ?? props.ultraDefaultTiers;
  const dirtyLabels = () =>
    ULTRA_ROLES.filter(([role]) => tiers()?.[role] !== props.ultraDefaultTiers?.[role]).map(([, label]) =>
      t("Default tier: {role}", { role: label }),
    );
  const saveItems = () => {
    const [submitted, save, labels] = [draft(), props.onSaveUltraDefaultTiers, dirtyLabels()];
    if (!submitted || !save || !labels.length) return [];
    const run = async () => {
      await save(submitted);
      setDraft((current) => (current === submitted ? undefined : current));
    };
    return [{ key: "ultra_default_tiers", label: labels.join(t(", ")), run }];
  };
  return {
    tiers,
    edit: (next: UltraDefaultTiers) => setDraft(next),
    canSave: () => !!props.onSaveUltraDefaultTiers,
    dirtyLabels,
    saveItems,
    discard: () => setDraft(undefined),
  };
}

export type UltraDraft = ReturnType<typeof createUltraDraft>;
