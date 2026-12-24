import type { ClaudeChannel } from "../../../types.ts";
import { createSettingsDraft } from "./createSettingsDraft.ts";

export function createChannelDraft(
  load: () => Promise<ClaudeChannel> | undefined,
  save: (channel: ClaudeChannel) => Promise<ClaudeChannel>,
) {
  return createSettingsDraft({
    key: "claude_channel",
    label: "Claude 通道",
    canSave: () => true,
    load: () => load()?.then((channel) => ({ channel })),
    persist: async ({ channel }) => ({ channel: await save(channel) }),
  });
}
