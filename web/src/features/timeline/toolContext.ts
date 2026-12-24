import { createContext } from "solid-js";
import type { SubagentItem } from "../../types.ts";

export const ChildSessionOpener = createContext<(id: string) => void>();

export const ToolContentReader = createContext<(sessionId: string, seq: string) => Promise<void>>();

/** 子代理列表里的最新信息和走表时间，时间线行用 / Live list data and a clock for timeline subagent rows. */
export interface SubagentLiveInfo {
  lookup: (childId?: string, callId?: string) => SubagentItem | undefined;
  now: () => number;
}

export const SubagentLive = createContext<SubagentLiveInfo>();
