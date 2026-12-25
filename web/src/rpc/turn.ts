import { t } from "../i18n/translate.ts";
import { randomUuid } from "../lib/uuid.ts";
import type { HarnessRpcClient } from "./client.ts";
import { RpcError, RpcUnconfirmedError } from "./codec.ts";
import { HotDrainingError, isDrainingStatus, retryWhileDraining } from "./hotRetry.ts";

export interface ComposerSendParams {
  session_id: string;
  text: string;
  attachments?: string[];
  delivery: "queue" | "steer";
}

export function isTransientDisconnectError(err: unknown): boolean {
  return err instanceof Error && /WebSocket is not open/i.test(err.message);
}

/** Total time a send keeps retrying a hot-deploy drain or lost connection before it fails. */
export const SEND_RETRY_MAX_MS = 120_000;

export interface SendRetryOptions {
  maxMs?: number;
  sleep?: (ms: number) => Promise<void>;
  /** Called before each wait so the UI can show "deploy switching, will send shortly". */
  onWaiting?: () => void;
}

export async function sendComposerDraft(
  client: HarnessRpcClient,
  params: ComposerSendParams,
  onClear: () => void,
  commandId = randomUuid(),
  retry: SendRetryOptions = {},
): Promise<boolean> {
  const trimmed = params.text.trim();
  if (!trimmed && !params.attachments?.length) return false;
  const started = Date.now();
  const maxMs = retry.maxMs ?? SEND_RETRY_MAX_MS;
  const sleep = retry.sleep ?? ((ms: number) => new Promise<void>((r) => setTimeout(r, ms)));
  for (let attempt = 0; ; attempt++) {
    try {
      await sendTurnOnce(client, params, trimmed, commandId);
      break;
    } catch (err) {
      const transientClosed = isTransientDisconnectError(err) && !client.isManuallyDisconnected;
      const retryable =
        (err instanceof RpcError && err.code === -32006) || err instanceof RpcUnconfirmedError || transientClosed;
      const delay = Math.min(500 * 2 ** attempt, 8000);
      if (!retryable || Date.now() - started + delay > maxMs) throw err;
      retry.onWaiting?.();
      await sleep(delay);
    }
  }
  onClear();
  return true;
}

async function sendTurnOnce(
  client: HarnessRpcClient,
  params: ComposerSendParams,
  trimmed: string,
  commandId: string,
): Promise<void> {
  await client.mutate(
    "turn.send",
    {
      session_id: params.session_id,
      content: trimmed ? [{ type: "text", text: trimmed }] : [],
      ...(params.attachments?.length ? { attachments: params.attachments } : {}),
      delivery: params.delivery,
    },
    { dedupeKey: `turn.send:${commandId}`, commandId, retryDraining: false },
  );
}

// Stop must work without the timeline socket. A lost HTTP reply is retried
// with the same command envelope, never as a second stop.
export function interruptTurn(
  sessionId: string,
  runId: string,
  csrfToken: string,
  send: typeof fetch = fetch,
): Promise<{ status: "requested" | "already_terminal" }> {
  const command = { id: randomUuid(), created_at_ms: Date.now() };
  return retryWhileDraining(() => interruptTurnOnce(sessionId, runId, csrfToken, send, command));
}

async function interruptTurnOnce(
  sessionId: string,
  runId: string,
  csrfToken: string,
  send: typeof fetch,
  command: { id: string; created_at_ms: number },
): Promise<{ status: "requested" | "already_terminal" }> {
  const body = JSON.stringify({
    session_id: sessionId,
    run_id: runId,
    reason: "user_stop",
    command,
  });
  for (let attempt = 0; ; attempt++) {
    let response: Response;
    try {
      response = await send("/api/turn/interrupt", {
        method: "POST",
        credentials: "same-origin",
        body,
        headers: { "Content-Type": "application/json", "X-Harness-CSRF": csrfToken },
        signal: AbortSignal.timeout(4000),
      });
    } catch (err) {
      if (attempt >= 2) throw err;
      await new Promise((resolve) => setTimeout(resolve, 250 * (attempt + 1)));
      continue;
    }
    if (!response.ok) {
      const text = await response.text().catch(() => "");
      if (isDrainingStatus(response.status, text)) throw new HotDrainingError();
      throw new Error(t("The turn could not be stopped (HTTP {status})", { status: response.status }));
    }
    return await response.json();
  }
}
