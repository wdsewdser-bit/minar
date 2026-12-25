import { createSignal } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { explainError } from "../../lib/errors.ts";
import { randomUuid } from "../../lib/uuid.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import { RpcError, RpcUnconfirmedError, rpcErrorText } from "../../rpc/codec.ts";
import type { NewSession } from "../../rpc/methods.ts";
import type { StateAction } from "../../state/actions.ts";
import { buildCreateSessionParams } from "../../state/selectors.ts";
import type { AppState, SessionView, Tier } from "../../types.ts";
import type { ComposerDrafts } from "../composer/composerDrafts.ts";
import type { FirstSession } from "../composer/firstSession.ts";

/** The two ways to a new session: with the first message of the home page, and with the form of a dialog. */
export function createNewSession(deps: {
  client: HarnessRpcClient;
  state: () => AppState;
  dispatch: (action: StateAction) => void;
  activeSession: () => SessionView | null;
  defaultBaselineTier: () => Tier;
  composerDrafts: ComposerDrafts;
  firstSession: FirstSession;
  refreshSessionDirectory: () => Promise<boolean>;
  setSessionFilter: (filter: "active") => void;
  leaveSettings: () => void;
  setSheet: (sheet: null) => void;
  setActionFeedback: (message: string) => void;
}) {
  const { client, state, setActionFeedback } = deps;
  const [creating, setCreating] = createSignal(false);
  const [homeWorkspacePick, setHomeWorkspacePick] = createSignal("");
  const [dialogOpen, setDialogOpen] = createSignal(false);
  const [title, setTitle] = createSignal("");
  const [workspaceMode, setWorkspaceMode] = createSignal<"existing" | "custom">("existing");
  const [workspaceId, setWorkspaceId] = createSignal("default");
  const [workspacePath, setWorkspacePath] = createSignal("");
  const [ultra, setUltra] = createSignal(false);
  const [error, setError] = createSignal("");

  const homeWorkspace = () => {
    const known = state().workspaces;
    const has = (id: string) => known.some((w) => w.workspace_id === id);
    return has(homeWorkspacePick())
      ? homeWorkspacePick()
      : has("default")
        ? "default"
        : (known[0]?.workspace_id ?? "default");
  };
  const defaultTitle = () => t("Session {n}", { n: Object.keys(state().sessions).length + 1 });

  /** Makes the session that the first message of the home page goes to. */
  const createDefaultSession = async (deviceId: string) => {
    setCreating(true);
    setActionFeedback(t("Creating a session…"));
    try {
      return await deps.firstSession.create(client, deviceId, {
        workspace_id: homeWorkspace(),
        title: defaultTitle(),
        baseline_tier: deps.defaultBaselineTier(),
        inherit_auto_selection: true,
        policy_id: "default",
      });
    } catch (err) {
      setActionFeedback(
        err instanceof RpcUnconfirmedError
          ? t(
              "It is not known whether the session was created, so the message was not sent. When the connection is back, press Send: it asks about the same request again.",
            )
          : t("Could not create a session: {error}", { error: explainError(err) }),
      );
    } finally {
      setCreating(false);
    }
  };

  /** The request whose answer was lost: another click on the same form confirms it and does not make a second session. */
  let unconfirmed: { form: string; params: NewSession; commandId: string } | undefined;

  const openDialog = () => {
    unconfirmed = undefined;
    setUltra(false);
    setTitle("");
    setError("");
    const current = deps.activeSession()?.workspaceId;
    const known = state().workspaces;
    const existing = known.filter((w) => w.exists !== false);
    setWorkspaceMode("existing");
    setWorkspaceId(
      current && existing.some((w) => w.workspace_id === current)
        ? current
        : (existing[0]?.workspace_id ?? known[0]?.workspace_id ?? "default"),
    );
    setWorkspacePath("");
    setDialogOpen(true);
    void deps.refreshSessionDirectory();
  };

  const submit = async (e: Event) => {
    e.preventDefault();
    if (creating()) return;
    const built = buildCreateSessionParams({
      mode: workspaceMode(),
      selectedWorkspaceId: workspaceId(),
      customWorkspacePath: workspacePath(),
      title: title(),
      defaultTitle: defaultTitle(),
      baselineTier: deps.defaultBaselineTier(),
      ultra: ultra(),
    });
    if (!built.ok) {
      setError(built.error);
      return;
    }
    const form = JSON.stringify([workspaceMode(), workspaceId(), workspacePath(), title(), ultra()]);
    const attempt =
      unconfirmed?.form === form
        ? unconfirmed
        : { form, params: { ...built.params, inherit_auto_selection: true }, commandId: randomUuid() };
    unconfirmed = attempt;
    setCreating(true);
    setError("");
    try {
      const created = await client.mutate("session.create", attempt.params, { commandId: attempt.commandId });
      const sid = created?.session_id;
      if (typeof sid !== "string" || !sid.trim()) {
        setError(t("The server did not confirm the new session. Refresh the list of sessions and try again"));
        return;
      }
      unconfirmed = undefined;
      if (!state().activeSessionId) deps.composerDrafts.moveUnassigned(sid);
      setDialogOpen(false);
      deps.setSessionFilter("active");
      deps.dispatch({ type: "session.select", sessionId: sid, title: String(attempt.params.title ?? "") });
      deps.leaveSettings();
      deps.setSheet(null);
      await deps.refreshSessionDirectory();
      setActionFeedback(t("The new session is open"));
    } catch (err) {
      if (err instanceof RpcError) unconfirmed = undefined;
      setError(explainError(rpcErrorText(err)));
    } finally {
      setCreating(false);
    }
  };

  return {
    creating,
    homeWorkspace,
    setHomeWorkspacePick,
    createDefaultSession,
    dialogOpen,
    openDialog,
    closeDialog: () => setDialogOpen(false),
    title,
    setTitle,
    workspaceMode,
    setWorkspaceMode,
    workspaceId,
    setWorkspaceId,
    workspacePath,
    setWorkspacePath,
    ultra,
    setUltra,
    error,
    clearError: () => setError(""),
    submit,
  };
}
