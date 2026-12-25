import type { StateAction } from "../state/actions.ts";
import type { AppState, SessionView } from "../types.ts";

/** The ways to another session: from a list, and from anywhere else by its id. */
export function createSessionOpener(deps: {
  state: () => AppState;
  dispatch: (action: StateAction) => void;
  /** An archived session that is read on purpose. */
  setOpenedArchive: (sessionId: string | null) => void;
  setActionFeedback: (message: string) => void;
  leaveSettings: (then: () => void) => void;
  closeSheet: () => void;
  /** Closes what lies over the chat. */
  showChat: () => void;
}) {
  const { state, dispatch } = deps;
  const selectSession = (sess: SessionView) => {
    deps.setOpenedArchive(sess.archived ? sess.session_id : null);
    if (state().activeSessionId !== sess.session_id) deps.setActionFeedback("");
    dispatch({ type: "session.select", sessionId: sess.session_id });
    deps.closeSheet();
  };
  /** Shows a session from wherever the user is, for example from a notification while the settings page is open. */
  const openSession = (sessionId: string, title?: string) => {
    if (!state().sessions[sessionId] && title !== undefined) {
      dispatch({ type: "session.directory_synced", items: [{ session_id: sessionId, title }] });
    }
    const session = state().sessions[sessionId];
    if (!session) return;
    deps.leaveSettings(() => {
      selectSession(session);
      deps.showChat();
    });
  };
  return { selectSession, openSession };
}
