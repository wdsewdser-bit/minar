import type { AssembledBaseline } from "../rpc/baseline.ts";
import type {
  DeviceScope,
  DurableEvent,
  FeaturePreset,
  HarnessFeatures,
  LiveBlock,
  ModelPoolItem,
  QuotaBucketStatus,
  SessionDirectoryItem,
  TierBindingInfo,
  WorkspaceInfo,
} from "../types.ts";

/** One kind of action. */
export type ActionOf<T extends StateAction["type"]> = Extract<StateAction, { type: T }>;

export type StateAction =
  | {
      type: "connection.status";
      status: "disconnected" | "connecting" | "connected" | "error";
      error?: string | null;
    }
  | {
      type: "connection.initialized";
      serverInstanceId: string;
      logEpoch: string;
      device: { id: string; scopes: DeviceScope[] };
      advertisedMethods: string[];
    }
  | { type: "baseline.commit"; baseline: AssembledBaseline; logEpoch: string; keepHome?: boolean }
  | { type: "event.received"; event: DurableEvent; keepHome?: boolean }
  | { type: "session.history_prepended"; sessionId: string; before: string; events: DurableEvent[]; earlier?: string }
  | { type: "tool.content.loaded"; sessionId: string; seq: string; fields: Record<string, unknown> }
  | { type: "message.content.loaded"; sessionId: string; messageId: string; text: string; field?: "text" | "reasoning" }
  | { type: "stream.snapshot"; block: LiveBlock }
  | { type: "session.select"; sessionId: string; title?: string }
  | { type: "session.history_loaded"; sessionId: string; events: DurableEvent[] }
  | {
      type: "session.directory_synced";
      items: SessionDirectoryItem[];
      workspaces?: WorkspaceInfo[];
      openedArchive?: string | null;
      keepHome?: boolean;
    }
  | { type: "session.deleted"; sessionId: string }
  | { type: "capability.unsupported"; method: string; message?: string }
  | {
      type: "features.updated";
      features: HarnessFeatures;
      activePreset?: FeaturePreset | null;
    }
  | {
      type: "tiers.updated";
      tiers: TierBindingInfo[];
      availableModels?: ModelPoolItem[];
    }
  | {
      type: "usage.updated";
      quotaBuckets?: QuotaBucketStatus[];
      cacheTtlRemainingMs?: number | null;
      observedAtMs?: number;
    }
  | { type: "permission.expired"; permissionId: string }
  | { type: "notice.push"; message: string }
  | { type: "notice.clear"; index: number };
