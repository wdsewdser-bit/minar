import { t } from "../../../i18n/translate.ts";
import type { ClaudeChannel } from "../../../types.ts";
import { createSettingsDraft } from "./createSettingsDraft.ts";

export interface ChannelSource {
  loadClaudeChannel?: () => Promise<ClaudeChannel>;
  saveClaudeChannel?: (channel: ClaudeChannel) => Promise<ClaudeChannel>;
}

/** How Claude is reached. */
export function createChannelDraft(props: ChannelSource) {
  const canSave = () => !!props.saveClaudeChannel;
  const state = createSettingsDraft({
    key: "claude_channel",
    label: t("Claude channel"),
    canSave,
    load: () => props.loadClaudeChannel?.().then((channel) => ({ channel })),
    persist: async ({ channel }) => ({ channel: await props.saveClaudeChannel!(channel) }),
  });
  return { ...state, available: () => !!props.loadClaudeChannel && canSave() };
}

export type ChannelDraft = ReturnType<typeof createChannelDraft>;
