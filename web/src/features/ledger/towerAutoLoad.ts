/**
 * 账本的自动读取：同一条连接上读失败过的会话不再自动重读，否则忙碌标志一复位就会再发一次，
 * 不停循环并刷出一串重复提示。换会话、重连或手动刷新后照常读取。
 * Automatic ledger load: a session whose read failed on this connection is not re-read on its own,
 * or the request would repeat forever with a stream of identical notices. Another session, a
 * reconnect or a manual refresh reads again.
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
