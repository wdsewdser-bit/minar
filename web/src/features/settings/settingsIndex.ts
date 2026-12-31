import { t } from "../../i18n/translate.ts";
import { FEATURE_FLAGS_META, type FeatureFlagMeta } from "./featureMeta.ts";

export type SettingsSection =
  "features" | "tiers" | "decision" | "providers" | "mcp" | "devices" | "appearance" | "advanced";

interface SectionInfo {
  /** Other views open a section by its id. */
  id: SettingsSection;
  title: string;
  lead: string;
  /** Listed after the others, under a heading of its own. */
  advanced?: true;
  /** What the search shows for the section as a whole. */
  contents: string;
  /** More words that find it. */
  words: string;
}

/** In the order of the navigation. */
export const SETTINGS_SECTIONS: readonly SectionInfo[] = [
  {
    id: "features",
    title: t("Presets"),
    lead: t("Choose a preset for the way of working, and see the state of the disk, the database and hot updates."),
    contents: t("Ways of working (save context / balanced / classic)"),
    words: t("preset ultra_saver balanced vanilla disk health"),
  },
  {
    id: "tiers",
    title: t("Models and tiers"),
    lead: t(
      "The shared model pool, the main and second models of the four tiers, and the default tiers of the Ultra roles.",
    ),
    contents: t("Shared model pool and the models of the four tiers (low / med / high / xhigh)"),
    words: t("model pool tier ultra output limit"),
  },
  {
    id: "providers",
    title: t("Providers and accounts"),
    lead: t("Connect model providers, and manage logins and the credentials on this computer."),
    contents: t("Connections to providers, the ChatGPT login and the Claude channel"),
    words: t("provider api key chatgpt claude account"),
  },
  {
    id: "devices",
    title: t("Devices and pairing"),
    lead: t("See the rights of this device, create pairing codes for phones and revoke paired devices."),
    contents: t("QR code for pairing, rights and logging out"),
    words: t("device pair qr logout phone"),
  },
  {
    id: "appearance",
    title: t("Appearance and general"),
    lead: t(
      "Try the three themes Obsidian Dark, Charcoal Dark and Ivory Light, the accent color and the settings for messages.",
    ),
    contents: t("Three themes (Obsidian Dark / Charcoal Dark / Ivory Light), accent color and notifications"),
    words: t("theme accent dark light charcoal color notify notification draft"),
  },
  {
    id: "advanced",
    title: t("Features and context"),
    lead: t(
      "The context limit, limits for new windows, old images, checks, help for the low tier, subagents, keeping the cache warm and experiments.",
    ),
    advanced: true,
    contents: t("Context limit, limits for new windows, old images and keeping the cache warm"),
    words: t("context window handoff image_ttl_turns cache keepalive keep warm preflight check"),
  },
  {
    id: "decision",
    title: t("Automation"),
    lead: t(
      "Scheduled tasks, wrapping up and waking up with the quota, the automatic tier and going on after an early stop.",
    ),
    advanced: true,
    contents: t("Scheduled tasks, waking up with the quota and the automatic tier"),
    words: t("automation schedule cron interval quota decision continue tier"),
  },
  {
    id: "mcp",
    title: t("MCP servers"),
    lead: t("Connect outside MCP servers and manage their tools."),
    advanced: true,
    contents: t("Outside MCP servers and reconnecting"),
    words: t("mcp server tools"),
  },
];

/** The rows of the section "advanced" that are not a feature flag, with more words that find them. */
const ROWS = {
  global_context_window: [t("Global default of the context limit"), t("context_window 256k context limit")],
  default_max_output_tokens: [
    t("Global default of the output limit"),
    t("default_max_output_tokens max_output output limit"),
  ],
  handoff_percent: [
    t("Limits for a new window"),
    t("reminder automatic handoff_soft_remind_percent handoff_force_percent"),
  ],
  text_picture_models: [
    t("Models that get pictures"),
    t(
      "text_picture_models text_picture_styles text_pictures style roomy standard proportional ditto condensed compact",
    ),
  ],
  image_ttl_turns: [t("Turns that keep their images"), t("image_ttl_turns images TTL")],
  tool_surface_mode: [t("Tool surface"), "tool_surface_mode compact_2 classic_tools run_code"],
  anti_slump_mode: [t("How the low tier gets help"), t("anti-slump anti_slump_mode subagent borrow")],
  session_subagents: [t("Subagents in this session"), "enable_subagents"],
  cache_keepalive: [t("Keep the prompt cache warm"), t("cache keepalive TTL idle keep warm")],
} as const;
export type SettingsRowId = keyof typeof ROWS;

const contains = (query: string, ...texts: string[]) =>
  texts.join(" ").toLowerCase().includes(query.trim().toLowerCase());

/** Whether the search leaves a row on the page. An empty query leaves all of them. */
export const showsRow = (query: string, row: SettingsRowId) => contains(query, ...ROWS[row]);
export const showsFlag = (query: string, flag: FeatureFlagMeta) => contains(query, flag.name, flag.about, flag.key);

export interface SettingsHit {
  section: SettingsSection;
  label: string;
  sub: string;
}

const MAX_HITS = 8;

/** The places in the settings that a query finds, whole sections first. */
export function searchSettings(query: string): SettingsHit[] {
  if (!query.trim()) return [];
  const advanced = (label: string): SettingsHit => ({ section: "advanced", label, sub: t("Features and context") });
  return [
    ...SETTINGS_SECTIONS.filter((section) => contains(query, section.contents, section.words)).map((section) => ({
      section: section.id,
      label: section.contents,
      sub: section.title,
    })),
    ...Object.values(ROWS)
      .filter((texts) => contains(query, ...texts))
      .map(([title]) => advanced(title)),
    ...FEATURE_FLAGS_META.filter((flag) => showsFlag(query, flag)).map((flag) => advanced(flag.name)),
  ].slice(0, MAX_HITS);
}
