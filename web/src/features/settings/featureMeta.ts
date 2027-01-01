import { t } from "../../i18n/translate.ts";
import type { FeaturePreset, HarnessFeatures, Tier, UltraRole } from "../../types.ts";

export interface PresetMeta {
  id: FeaturePreset;
  name: string;
  about: string;
  highlights: string[];
}

export const PRESET_META: PresetMeta[] = [
  {
    id: "ultra_saver",
    name: t("Save context"),
    about: t(
      "Works with run_code as the only tool entry, sums up long conversations, folds logs and watches for loops.",
    ),
    highlights: [t("One tool entry"), t("Long conversations summed up"), t("Logs folded"), t("Hint about loops")],
  },
  {
    id: "balanced",
    name: t("Balanced"),
    about: t(
      "Separate tools to read, write, edit and run commands. Long conversations are summed up, syntax is checked, and the low tier gets help.",
    ),
    highlights: [t("Separate tools"), t("Long conversations summed up"), t("Syntax check"), t("Few interventions")],
  },
  {
    id: "vanilla_classic",
    name: t("Classic"),
    about: t(
      "Separate tools, no shortening of the history and no interventions. The browser, previews of screenshots and the record of the quota stay.",
    ),
    highlights: [t("Separate tools"), t("History unchanged"), t("No interventions")],
  },
];

export type BooleanFeatureKey = Exclude<
  keyof HarnessFeatures,
  "tool_surface_mode" | "anti_slump_mode" | "image_ttl_turns" | "handoff_soft_remind_percent" | "handoff_force_percent"
>;

export type FeatureFlagGroup = "core" | "experimental";

export type FeatureCategory = "context" | "tooling" | "routing" | "subagents" | "experimental";

export interface FeatureCategoryMeta {
  id: FeatureCategory;
  title: string;
  sub: string;
}

export const FEATURE_CATEGORIES: ReadonlyArray<FeatureCategoryMeta> = [
  {
    id: "context",
    title: t("Context and new windows"),
    sub: t("Limit of the context, automatic new windows, old images and a shorter history."),
  },
  {
    id: "tooling",
    title: t("Tools and checks"),
    sub: t(
      "How the tools are offered, checks of syntax and build after writing, shorter command output and the built-in browser.",
    ),
  },
  {
    id: "routing",
    title: t("Tiers and help"),
    sub: t("Help when the low tier keeps failing or gets stuck, and a look at the code before the answer."),
  },
  {
    id: "subagents",
    title: t("Subagents and usage"),
    sub: t("Whether subagents may work, the quota of each turn, and the setting of the chosen session."),
  },
  {
    id: "experimental",
    title: t("Experiments"),
    sub: t("Optional extras for certain channels or new ways of working."),
  },
];

export interface FeatureFlagMeta {
  about: string;
  key: BooleanFeatureKey;
  name: string;
  group: FeatureFlagGroup;
  category: FeatureCategory;
}

export const FEATURE_FLAGS_META: FeatureFlagMeta[] = [
  // Context and handoff
  {
    key: "enable_skeletal_handoff",
    name: t("New windows for long conversations"),
    about: t(
      "When the context limit comes near, the early history is summed up into chapters and the ledger, and the work goes on in a new window.",
    ),
    group: "core",
    category: "context",
  },
  {
    key: "enable_in_turn_handoff",
    name: t("New windows inside a turn"),
    about: t(
      "A long task can get its new window between two tool calls and go on without a break. Needs the setting above.",
    ),
    group: "core",
    category: "context",
  },
  {
    key: "enable_rewind_squash",
    name: t("Fold the steps between checkpoints"),
    about: t(
      "Where the channel supports it, the attempts between the checkpoints of finished tasks become a short summary. That saves context.",
    ),
    group: "core",
    category: "context",
  },
  {
    key: "enable_rationale",
    name: t("Drop old thinking after a turn"),
    about: t(
      "Where the channel supports it, the thinking of ended turns is not sent again. Reasons for tool calls stay optional.",
    ),
    group: "core",
    category: "context",
  },
  {
    key: "enable_thinking_tail_strip",
    name: t("Drop the last thinking when idle"),
    about: t(
      "After a turn, old thinking at the end of the context is removed where the channel allows it, so later requests are smaller.",
    ),
    group: "core",
    category: "context",
  },
  {
    key: "enable_inline_notes",
    name: t("Notes in answers go to the ledger"),
    about: t(
      "Rules and results that an answer marks with <note> are added to the ledger, which every new window keeps. Text in code blocks is skipped.",
    ),
    group: "core",
    category: "context",
  },

  // Tool surface and safety check
  {
    key: "enable_silent_preflight",
    name: t("Silent syntax check after writing"),
    about: t(
      "After changes to source files a light syntax check runs. It finds missing brackets and other syntax errors early.",
    ),
    group: "core",
    category: "tooling",
  },
  {
    key: "enable_tier2_preflight",
    name: t("Silent check of types and build"),
    about: t(
      "After the syntax check, an incremental check of types or of the build runs too (such as tsc or cargo check), so errors show up earlier.",
    ),
    group: "core",
    category: "tooling",
  },
  {
    key: "enable_bash_compress",
    name: t("Shorten long output of successful commands"),
    about: t(
      "Long logs of commands that end with code 0 are shortened to save context. The assistant can still ask for the full output.",
    ),
    group: "core",
    category: "tooling",
  },
  {
    key: "enable_browser",
    name: t("Built-in browser"),
    about: t(
      "New sessions may browse and take screenshots with the built-in headless browser. The rights of existing sessions do not change.",
    ),
    group: "core",
    category: "tooling",
  },
  {
    key: "enable_web_search",
    name: t("Web search"),
    about: t(
      "The assistant can search the internet and read public pages. This uses your ChatGPT account, whichever model you talk to.",
    ),
    group: "core",
    category: "tooling",
  },
  {
    key: "enable_chat_image_preview",
    name: t("Images and screenshots in the chat"),
    about: t(
      "Shows screenshots of the tools as small pictures in the timeline. Point at one for a preview, click to enlarge it.",
    ),
    group: "core",
    category: "tooling",
  },

  // Routing and guard rails
  {
    key: "enable_anti_slump",
    name: t("Help when the low tier gets stuck"),
    about: t(
      "When the low tier keeps getting the same error or gets stuck, a subagent of the med tier helps, or the tier goes up for a while.",
    ),
    group: "core",
    category: "routing",
  },
  {
    key: "soft_gate",
    name: t("Hint when there is no progress"),
    about: t(
      "When the assistant repeats similar actions without real progress, a gentle hint tells it to try something else.",
    ),
    group: "core",
    category: "routing",
  },
  {
    key: "enable_prefetch",
    name: t("Look up code before the answer"),
    about: t(
      "For questions where it helps, matching parts of the code are found first, so the main model searches less.",
    ),
    group: "core",
    category: "routing",
  },

  // Subagents and usage
  {
    key: "enable_subagents",
    name: t("Allow subagents and teams"),
    about: t(
      "The main session may start parallel subagents or an Ultra team. A single session can have its own setting below.",
    ),
    group: "core",
    category: "subagents",
  },
  {
    key: "enable_turn_quota",
    name: t("Record the quota of each turn"),
    about: t(
      "Reads the quota of the subscription before and after each turn, to follow what it costs. Use by other sessions of the same account can be included.",
    ),
    group: "core",
    category: "subagents",
  },

  // Experiments
  {
    key: "agy_resident",
    name: t("Keep AGY running in the background"),
    about: t(
      "Native AGY sessions that can be reused share one interactive AGY process, so the first word comes sooner. After an error, single runs are used again.",
    ),
    group: "experimental",
    category: "experimental",
  },
  {
    key: "agy_gateway",
    name: t("Local Gemini gateway for AGY"),
    about: t(
      "AGY goes through the local gateway for native Gemini requests, which can send thinking signatures again. A failure of the gateway is shown as an error, the CLI does not take over.",
    ),
    group: "experimental",
    category: "experimental",
  },
  {
    key: "enable_mistake_notes",
    name: t("Notes about mistakes"),
    about: t(
      "For all sessions and channels. When a tool failed and the assistant fixed and checked it, it writes a short note on how to avoid the mistake. New windows get these notes. Needs “New windows for long conversations”.",
    ),
    group: "experimental",
    category: "experimental",
  },
  {
    key: "targeted_verify",
    name: t("Tool for single tests after writing"),
    about: t(
      "Gives the assistant a tool that runs chosen pytest cases after a change and compares them with the state before.",
    ),
    group: "experimental",
    category: "experimental",
  },
  {
    key: "trace_bundling",
    name: t("Source lines with a failed command"),
    about: t(
      "When the output of a failed command contains a stack trace that can be read, the lines around the error are added from the working directory.",
    ),
    group: "experimental",
    category: "experimental",
  },
  {
    key: "proof_carrying_patch",
    name: t("Tie test results to file versions"),
    about: t(
      "Checks whether a passed test still matches the files as they are now, so that an old result is not used after a change.",
    ),
    group: "experimental",
    category: "experimental",
  },
  {
    key: "receipt_facts",
    name: t("Facts in command results"),
    about: t(
      "Adds to the results of supported commands which files changed and what was checked, and says what is unknown.",
    ),
    group: "experimental",
    category: "experimental",
  },
  {
    key: "compact_edit_ack",
    name: t("Short receipts for written files"),
    about: t(
      "The model gets a shorter confirmation after writing a file. The list of changes and going back stay the same.",
    ),
    group: "experimental",
    category: "experimental",
  },
  {
    key: "object_object_hint",
    name: t("Hint about [object Object]"),
    about: t("When the output of run_code keeps showing [object Object], the assistant is told to use JSON.stringify."),
    group: "experimental",
    category: "experimental",
  },
  {
    key: "numbered_experience",
    name: t("Numbered notes of experience"),
    about: t(
      "What the assistant learned is kept note by note and word for word for the next window. It adds and removes notes instead of writing one paragraph again each time.",
    ),
    group: "experimental",
    category: "experimental",
  },
  {
    key: "text_pictures",
    name: t("Large texts as pictures"),
    about: t(
      "The chosen models get large results and the overview of a new window as pictures, on every channel that takes images. A picture costs Claude less than half of the text, and GPT about two thirds. What is easy to misread goes along as text.",
    ),
    group: "experimental",
    category: "experimental",
  },
  {
    key: "handoff_pictures",
    name: t("Compress context handoffs"),
    about: t(
      "Takes effect at the next window. Selected vision models get historical task details as pictures when cheaper. Current tasks, rules and exact file anchors stay text. Original records remain available; unsupported or uneconomical pictures fall back to text.",
    ),
    group: "experimental",
    category: "experimental",
  },
  {
    key: "program_pictures",
    name: t("Own programs as pictures"),
    about: t(
      "With large texts as pictures, the long programs that the chosen models write are also drawn, above what they printed, before the next request reads them. On a Claude subscription this needs the context window to change within a turn.",
    ),
    group: "experimental",
    category: "experimental",
  },
];

export const TIER_ORDER: Tier[] = ["low", "med", "high", "xhigh"];

export const ULTRA_ROLES: ReadonlyArray<[UltraRole, string]> = [
  ["main", t("Main session")],
  ["lead", t("Lead")],
  ["one_shot", t("Member for one task")],
  ["resident", t("Lasting member")],
  ["review", t("Reviewer")],
];
