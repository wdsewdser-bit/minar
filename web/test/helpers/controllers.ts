import { createInitialState } from "../../src/state/selectors.ts";

type CreateSafeRpc = (dispatch: () => void) => unknown;

/** What the controllers of the sessions read, with a stub server; a test overrides only what it observes. */
export const sessionDeps = (
  createSafeRpc: CreateSafeRpc,
  overrides: Record<string, unknown>,
  state = createInitialState(),
) => ({
  client: {},
  safeRpc: createSafeRpc(() => {}),
  state: () => state,
  dispatch: () => {},
  ready: () => true,
  can: () => true,
  activeSession: () => ({ session_id: "s1", title: "Original session" }),
  activeSessions: () => [],
  defaultBaselineTier: () => "med",
  composerDrafts: { moveUnassigned: () => false },
  firstSession: {},
  updateSession: async () => ({ ok: false }),
  refreshSessionDirectory: async () => true,
  setSessionFilter: () => {},
  leaveSettings: () => {},
  setSheet: () => {},
  setActionFeedback: () => {},
  ...overrides,
});

/** What the data of the inspector reads, with every method advertised. */
export const inspectorDeps = (createSafeRpc: CreateSafeRpc, overrides: Record<string, unknown>) => ({
  safeRpc: createSafeRpc(() => {}),
  ready: () => true,
  inspectorOpen: () => false,
  inspectorTab: () => "ledger",
  activeSession: () => ({ session_id: "s1" }),
  activeEvents: () => [],
  can: () => true,
  setActionFeedback: () => {},
  ...overrides,
});
