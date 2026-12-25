import { createSignal, onCleanup } from "solid-js";
import type { createUsagePolling } from "../features/usage/createUsagePolling.ts";
import { t } from "../i18n/translate.ts";
import { errorText, rawError } from "../lib/errors.ts";
import { compareSeq, laterSeq } from "../lib/seq.ts";
import { visibleTimer } from "../lib/visibility.ts";
import { HarnessRpcClient, type RpcNotification } from "../rpc/client.ts";
import {
  bootstrapSessionSubscription,
  directoryReplyIsCurrent,
  SESSION_DIRECTORY_LIMIT,
  type SessionDirectory,
} from "../rpc/history.ts";
import type { SafeRpc } from "../rpc/safeRpc.ts";
import type { StateAction } from "../state/actions.ts";
import type { AppState } from "../types.ts";
import type { createBuildReload } from "./createBuildReload.ts";
import type { createRpcBootstrap } from "./createRpcBootstrap.ts";

/** The connection to the server: signing on, catching up after a gap, and the list of sessions, which follows every change. */
export function createConnection(deps: {
  state: () => AppState;
  dispatch: (action: StateAction) => void;
  safeRpc: SafeRpc;
  build: ReturnType<typeof createBuildReload>;
  onNotification: (note: RpcNotification) => void;
  /** Stored drafts belong to one server and one device. */
  openDrafts: (logEpoch: string, deviceId: string) => void;
  /** Made later, with this client. */
  later: () => {
    bootstrap: ReturnType<typeof createRpcBootstrap>;
    usage: Pick<ReturnType<typeof createUsagePolling>, "readUsage">;
    keepHome: () => boolean;
  };
}) {
  const { state, dispatch, safeRpc, build, later } = deps;
  const [recoveryPaused, setRecoveryPaused] = createSignal(false);
  let bootstrapped = false;
  let directoryGseq: string | undefined;
  let directoryWanted = "0";
  let directoryTimer: (() => void) | undefined;
  let directoryInFlight = false;
  onCleanup(() => directoryTimer?.());

  const wsUrl = () => {
    const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
    return `${proto}//${window.location.host}/rpc`;
  };

  const client = new HarnessRpcClient({
    url: typeof window !== "undefined" ? wsUrl() : "ws://127.0.0.1:8787/rpc",
    onStatusChange: (status, detail) => {
      if (status === "connecting") setRecoveryPaused(false);
      dispatch({ type: "connection.status", status, error: detail ?? null });
      if (status === "connected") build.check();
      else {
        bootstrapped = false;
        build.forget();
        later().bootstrap.setTimelineEnabled(false);
        later().bootstrap.setCatalogState("pending");
        directoryTimer?.();
        directoryTimer = undefined;
      }
    },
    onReconnect: connectAndBootstrap,
    onRecoveryPaused: () => setRecoveryPaused(true),
    onInitialized: (init) => {
      deps.openDrafts(init.log_epoch, init.device.id);
      directoryGseq = undefined;
      directoryWanted = "0";
      dispatch({
        type: "connection.initialized",
        serverInstanceId: init.server_instance_id,
        logEpoch: init.log_epoch,
        device: init.device,
        advertisedMethods: init.capabilities.methods ?? [],
      });
    },
    onNotification: (note) => {
      deps.onNotification(note);
      if (note.type === "baseline.commit") scheduleDirectoryRefresh(note.baseline.cutGseq);
      else if (note.type === "watermark" || note.type === "resume.synced") scheduleDirectoryRefresh(note.gseq);
    },
    onCapabilityUnsupported: (method) => dispatch({ type: "capability.unsupported", method }),
  });

  function applyDirectory(directory: SessionDirectory) {
    const items = Array.isArray(directory?.items) ? directory.items : [];
    const current = directoryReplyIsCurrent(directory?.directory_gseq, directoryGseq);
    dispatch({
      type: "session.directory_synced",
      items,
      workspaces: current ? directory?.workspaces : undefined,
      openedArchive: later().bootstrap.openedArchive(),
      keepHome: later().keepHome(),
    });
    if (directory?.directory_gseq !== undefined && current) directoryGseq = directory.directory_gseq;
  }

  function scheduleDirectoryRefresh(gseq: string) {
    directoryWanted = laterSeq(gseq, directoryWanted);
    if (
      !client.isConnected ||
      directoryGseq === undefined ||
      compareSeq(directoryWanted, directoryGseq) <= 0 ||
      directoryTimer !== undefined ||
      directoryInFlight
    )
      return;
    directoryTimer = visibleTimer(
      () => {
        directoryTimer = undefined;
        const connection = client.initResult;
        directoryInFlight = true;
        void refreshSessionDirectory(true).then((ok) => {
          directoryInFlight = false;
          if (ok || connection !== client.initResult) scheduleDirectoryRefresh("0");
        });
      },
      1200,
      true,
    );
  }

  async function refreshSessionDirectory(incremental = false): Promise<boolean> {
    const connection = client.initResult;
    const res = await safeRpc(() =>
      client.call(
        "session.list",
        incremental && directoryGseq !== undefined
          ? { after_gseq: directoryGseq, limit: SESSION_DIRECTORY_LIMIT }
          : { limit: SESSION_DIRECTORY_LIMIT },
      ),
    );
    if (!res.ok || connection !== client.initResult) return false;
    applyDirectory(res.value);
    return true;
  }

  async function connectAndBootstrap() {
    try {
      const connection = await client.connect();
      const firstBootstrap = !bootstrapped;
      const boot = bootstrapSessionSubscription(client, {
        ...later().bootstrap.catalogTargets,
        applyDirectory,
        activeSession: () => state().activeSessionId,
        onError: (err) => dispatch({ type: "notice.push", message: rawError(err) }),
      });
      const features = firstBootstrap ? safeRpc(() => later().bootstrap.loadMachineFeatures(connection)) : undefined;
      await boot;
      if (connection !== client.initResult) return;
      later().bootstrap.setTimelineFailed(false);
      later().bootstrap.setTimelineEnabled(true);
      if (!firstBootstrap) return;
      await features;
      if (connection !== client.initResult) return;
      bootstrapped = true;
      await safeRpc(() => later().usage.readUsage());
    } catch (err) {
      if (client.isConnected) later().bootstrap.setTimelineFailed(true);
      dispatch({ type: "notice.push", message: t("Could not connect: {error}", { error: errorText(err) }) });
    }
  }

  return {
    client,
    recoveryPaused,
    connectAndBootstrap,
    refreshSessionDirectory,
    /** The next connection reads the settings and the usage again, for example for another login. */
    forgetBootstrap: () => {
      bootstrapped = false;
    },
  };
}
