import type { AccentPref, ThemePref } from "../../../lib/prefs.ts";

export interface AppearanceState {
  theme: ThemePref;
  accent: AccentPref;
  time: boolean;
  notify: boolean;
  local: boolean;
}
