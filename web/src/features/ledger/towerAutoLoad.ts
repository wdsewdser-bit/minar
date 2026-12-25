/**
 * Automatic ledger load: a session whose read failed on this connection is not re-read on its own, or the
 * request would repeat forever with a stream of identical notices. Another session, a reconnect or a manual
 * refresh reads again.
 */
export function towerAutoLoad(input: {
  open: boolean;
  ready: boolean;
  sessionId?: string;
  loadedSessionId?: string;
  failed?: { sessionId: string; connection: unknown };
  connection: unknown;
}): boolean {
  if (!input.open || !input.ready || !input.sessionId || input.loadedSessionId === input.sessionId) return false;
  return !(input.failed && input.failed.sessionId === input.sessionId && input.failed.connection === input.connection);
}
