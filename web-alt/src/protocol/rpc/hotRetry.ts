import { t } from "../i18n/translate.ts";
/** Backoff retry while a hot deploy drains ingress. */
export const HOT_RETRY_MAX_MS = 180_000;
export const HOT_DRAINING_CODE = "HOT_DEPLOY_DRAINING";
export const DRAINING_NOTICE = t("The server is being updated. It is tried again by itself");

export class HotDrainingError extends Error {
  readonly draining = true;
  constructor(message = HOT_DRAINING_CODE) {
    super(message);
    this.name = "HotDrainingError";
  }
}
/** A 503, or a body naming HOT_DEPLOY_DRAINING, means draining. */
export function isDrainingStatus(status: number, body: string): boolean {
  return status === 503 || body.includes(HOT_DRAINING_CODE);
}
export function isDrainingError(err: unknown): boolean {
  if (err instanceof HotDrainingError) return true;
  const e = err as { codeName?: unknown } | null;
  return typeof e === "object" && e !== null && e.codeName === HOT_DRAINING_CODE;
}
export function drainDelay(attempt: number): number {
  return Math.min(1000 * 2 ** attempt, 10_000);
}

export interface DrainRetryOptions {
  maxMs?: number;
  sleep?: (ms: number) => Promise<void>;
  now?: () => number;
  /** true before each wait, false once the retry loop ends (success, other error or give-up). */
  onWaiting?: (waiting: boolean) => void;
  /** Return true to stop retrying (user cancelled). */
  cancelled?: () => boolean;
}

/** Tries again only while the server drains, for at most maxMs in all; other errors are thrown as they are. */
export async function retryWhileDraining<T>(
  run: () => Promise<T>,
  isDraining: (err: unknown) => boolean = isDrainingError,
  opts: DrainRetryOptions = {},
): Promise<T> {
  const now = opts.now ?? Date.now;
  const sleep = opts.sleep ?? ((ms: number) => new Promise<void>((r) => setTimeout(r, ms)));
  const maxMs = opts.maxMs ?? HOT_RETRY_MAX_MS;
  const started = now();
  try {
    for (let attempt = 0; ; attempt++) {
      try {
        return await run();
      } catch (err) {
        const delay = drainDelay(attempt);
        if (!isDraining(err) || opts.cancelled?.() || now() - started + delay > maxMs) throw err;
        opts.onWaiting?.(true);
        await sleep(delay);
      }
    }
  } finally {
    opts.onWaiting?.(false);
  }
}
