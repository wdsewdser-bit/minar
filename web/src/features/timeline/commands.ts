import type { TimelineMessage } from "../../types.ts";
import type { InputWithdrawal } from "./withdrawInput.ts";

/** What a message can ask the app to do. */
export interface MessageCommands {
  unsupported: (method: string) => boolean;
  onPin: (messageId: string, pinned: boolean) => void;
  onFork?: (msg: TimelineMessage) => void;
  onRevert: (msg: TimelineMessage, turn: number) => void;
  onLoadFull: (msg: TimelineMessage) => Promise<unknown> | void;
  onLoadReasoning?: (msg: TimelineMessage) => Promise<{ ok: boolean }>;
  onCancelInput?: (sessionId: string, inputId: string) => Promise<InputWithdrawal>;
  onRestoreWithdrawn?: (msg: TimelineMessage) => void;
  onRestoreFailed?: (msg: TimelineMessage) => void;
  onFeedback: (text: string) => void;
}

export interface TimelineCommands extends MessageCommands {
  onShowReceipt?: (sessionId: string, runId: string) => void;
  onSkipPrefetch: (sessionId: string, callId: string) => Promise<unknown>;
  /** Sends "continue" after a last turn that was cut off; the draft in the composer stays. */
  onContinue?: () => void;
  continueBusy?: boolean;
}
