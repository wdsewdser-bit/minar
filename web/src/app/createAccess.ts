import { createMemo } from "solid-js";
import { createCan } from "../rpc/can.ts";
import { isMethodUnsupported } from "../state/selectors.ts";
import type { AppState, AuthSessionInfo } from "../types.ts";

/** Whether the server can be asked, and what it and the rights of this device allow. */
export function createAccess(state: () => AppState, authSession: () => AuthSessionInfo | null) {
  const connection = createMemo(() => state().connection);
  const scopes = createMemo(() => connection().device?.scopes ?? authSession()?.scopes ?? []);
  return {
    ready: createMemo(() => !!authSession() && connection().status === "connected"),
    scopes,
    canManage: createMemo(() => scopes().includes("manage")),
    can: createCan(connection, scopes),
    isUnsupported: (method: string) =>
      isMethodUnsupported(connection().advertisedMethods, connection().unsupportedMethods, method),
  };
}
