import { createEffect, createMemo, createSignal, on, onCleanup } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { createBusy } from "../../lib/busy.ts";
import { createPoll } from "../../lib/poll.ts";
import { type Can, readError } from "../../rpc/can.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { RpcArgs } from "../../rpc/methods.ts";
import type { SafeRpc } from "../../rpc/safeRpc.ts";
import type { DaemonRecord, JobRecord } from "../../rpc/wire.ts";
import type { DurableEvent, SessionView } from "../../types.ts";
import { extractDiffFilesFromEvents } from "./diffFiles.ts";
import { jobsFromEvents } from "./jobs.ts";
import type { NoteDraft } from "./LedgerTab.tsx";
import type { DiffFileSummary, WorkbenchTab } from "./types.ts";

const DAEMON_FEEDBACK = { start: t("started"), stop: t("stopped"), restart: t("restarted") };

type LedgerChange = Omit<RpcArgs<"ledger.update">[0], "session_id">;

const JOBS_POLL_MS = 5000;

export function createInspectorData(opts: {
  client: HarnessRpcClient;
  safeRpc: SafeRpc;
  ready: () => boolean;
  inspectorOpen: () => boolean;
  inspectorTab: () => WorkbenchTab;
  activeSession: () => SessionView | null;
  activeEvents: () => DurableEvent[];
  can: Can;
  setActionFeedback: (msg: string) => void;
}) {
  const [serverJobs, setServerJobs] = createSignal<JobRecord[] | null>(null);
  const [daemons, setDaemons] = createSignal<DaemonRecord[]>([]);
  const [daemonLogs, setDaemonLogs] = createSignal<{ id: string; lines: string[] } | null>(null);
  const [jobsLoading, setJobsLoading] = createSignal(false);
  const [jobsError, setJobsError] = createSignal("");
  const { busy: busyAction, runBusy } = createBusy();

  const diffFiles = createMemo(() => extractDiffFilesFromEvents(opts.activeEvents()));
  const totalDiffStats = createMemo(() => {
    let add = 0;
    let del = 0;
    for (const f of diffFiles()) {
      add += f.add;
      del += f.del;
    }
    return { count: diffFiles().length, add, del };
  });

  // What the tabs keep while another one is open or the inspector is closed.
  const [chosenFile, selectDiffFile] = createSignal("");
  /** The file on show: the chosen one, else the one that was there before, else the first. */
  const activeDiffFile = createMemo<DiffFileSummary | undefined>((shown) => {
    const find = (path?: string) => diffFiles().find((file) => file.path === path);
    return find(chosenFile()) ?? find(shown?.path) ?? diffFiles()[0];
  });
  const [noteDraft, setNoteDraft] = createSignal<NoteDraft>({
    open: false,
    kind: "constraint",
    text: "",
    pinned: true,
  });
  const changeNoteDraft = (change: Partial<NoteDraft>) => setNoteDraft((draft) => ({ ...draft, ...change }));

  const jobs = createMemo<JobRecord[]>(() => {
    const rpcJobs = serverJobs();
    if (rpcJobs !== null) return rpcJobs;
    return jobsFromEvents(opts.activeEvents());
  });

  // The session object changes with every event; only another session is a reason to ask again.
  const sessionId = createMemo(() => opts.activeSession()?.session_id);
  const showsTab = (tab: WorkbenchTab) => opts.ready() && opts.inspectorOpen() && opts.inspectorTab() === tab;
  const showsJobs = createMemo(() => showsTab("jobs"));

  const jobsPoll = createPoll({
    load: () => {
      setJobsLoading(true);
      const session_id = sessionId();
      const workspace_id = opts.activeSession()?.workspaceId;
      return Promise.allSettled([
        opts.can("job.list") ? opts.client.call("job.list", { session_id, include_finished: true, limit: 50 }) : null,
        opts.can("daemon.list") ? opts.client.call("daemon.list", { session_id, workspace_id }) : null,
      ]);
    },
    // A list that could not be read keeps its last known rows.
    apply: ([jobs, daemons]) => {
      if (jobs.status === "fulfilled") setServerJobs(jobs.value && (jobs.value.jobs ?? []));
      if (daemons.status === "fulfilled") setDaemons(daemons.value?.daemons ?? []);
      const errors = [jobs, daemons].map((result) => (result.status === "rejected" ? readError(result.reason) : ""));
      setJobsError(errors.find(Boolean) ?? "");
      setJobsLoading(false);
      return JOBS_POLL_MS;
    },
  });
  const refreshJobsAndDaemons = async () => {
    if (showsJobs()) await jobsPoll.refresh();
  };

  createEffect(
    on(
      () => [showsJobs(), sessionId(), opts.can("job.list"), opts.can("daemon.list")] as const,
      ([shown]) => {
        if (!shown) return;
        void jobsPoll.refresh();
        // The badge outlives the tab: without the list it follows the events of the session again.
        onCleanup(() => {
          jobsPoll.stop();
          setServerJobs(null);
          setDaemons([]);
          setDaemonLogs(null);
          setJobsError("");
          setJobsLoading(false);
        });
      },
    ),
  );

  const cancelJob = (jobId: string) =>
    runBusy(`job:${jobId}`, async () => {
      const res = await opts.safeRpc(() =>
        opts.client.mutate("job.cancel", { job_id: jobId, session_id: sessionId() }),
      );
      if (!res.ok) return;
      opts.setActionFeedback(t("Told job {id} to stop", { id: jobId.slice(0, 12) }));
      void refreshJobsAndDaemons();
    });

  const controlDaemon = (daemon: DaemonRecord, action: "start" | "stop" | "restart" | "logs") =>
    runBusy(`daemon:${daemon.daemon_id}:${action}`, async () => {
      const sid = sessionId();
      const res = await opts.safeRpc(() =>
        opts.client.mutate("daemon.control", {
          daemon_id: daemon.daemon_id,
          session_id: daemon.session_id ?? sid,
          workspace_id: daemon.workspace_id,
          action,
          tail_lines: action === "logs" ? 80 : undefined,
        }),
      );
      if (!res.ok) return;
      if (action !== "logs") {
        opts.setActionFeedback(t("Service {id} {state}", { id: daemon.daemon_id, state: DAEMON_FEEDBACK[action] }));
        void refreshJobsAndDaemons();
      } else if (sessionId() === sid) {
        setDaemonLogs({ id: daemon.daemon_id, lines: res.value.lines ?? [] });
      }
    });

  /** One change of the notes of the open session; tells whether it is saved. */
  const updateLedger = async (name: string, change: LedgerChange, done: string) => {
    const session_id = sessionId();
    if (!session_id) return false;
    const res = await runBusy(name, () =>
      opts.safeRpc(() => opts.client.mutate("ledger.update", { session_id, ...change })),
    );
    if (!res?.ok) return false;
    opts.setActionFeedback(done);
    return true;
  };
  const saveNoteDraft = async () => {
    const { kind, text, pinned } = noteDraft();
    const content = text.trim();
    if (!content) return;
    const saved = await updateLedger(
      "ledger:add",
      { action: "upsert", kind, status: "active", content, is_pinned: pinned },
      t("Entry added to the ledger. Every new window keeps it."),
    );
    // What was typed meanwhile is a new note.
    if (saved && noteDraft().text === text) changeNoteDraft({ text: "", open: false });
  };

  const ledgerNoteActions = () =>
    opts.can("ledger.update")
      ? {
          disabled: busyAction() !== "",
          onUpdateStatus: (note_id: string, status: string) =>
            void updateLedger(`ledger:${note_id}`, { action: "upsert", note_id, status }, t("Ledger entry updated")),
          onDelete: (note_id: string) =>
            void updateLedger(`ledger:del:${note_id}`, { action: "delete", note_id }, t("Ledger entry deleted")),
        }
      : undefined;

  return {
    diffFiles,
    totalDiffStats,
    activeDiffFile,
    selectDiffFile,
    noteDraft,
    changeNoteDraft,
    jobs,
    daemons,
    daemonLogs,
    setDaemonLogs,
    jobsLoading,
    jobsError,
    busyAction,
    refreshJobsAndDaemons,
    cancelJob,
    controlDaemon,
    saveNoteDraft,
    ledgerNoteActions,
  };
}
