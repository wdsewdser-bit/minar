import { createEffect, createMemo, createSignal, on, onCleanup } from "solid-js";
import type { SafeRpc } from "./appRpc.ts";
import { extractDiffFilesFromEvents } from "./diffFiles.ts";
import { createBusy } from "./lib/busy.ts";
import { explainError } from "./lib/errors.ts";
import { createPoll } from "./poll.ts";
import type { Can } from "./rpc/can.ts";
import { type HarnessRpcClient, RpcError } from "./rpcCore.ts";
import type { AutoMakefunSettings, DurableEvent, SessionView } from "./types.ts";
import {
  cancelJobRpc,
  controlDaemonRpc,
  deleteAutomationRpc,
  fallbackAutomationsFromMakefun,
  fallbackJobsFromEvents,
  listAutomationsRpc,
  listDaemonsRpc,
  listJobsRpc,
  runAutomationRpc,
  saveAutomationRpc,
  updateLedgerRpc,
} from "./workbenchRpc.ts";
import type { AutomationInput, AutomationRecord, DaemonRecord, JobRecord, WorkbenchTab } from "./workbenchTypes.ts";

/** 读取失败的说明；服务端没有这个方法不算失败 / Why a read failed; a missing method is not a failure. */
const readError = (err: unknown) => (err instanceof RpcError && err.isCapabilityUnsupported ? "" : explainError(err));

type LedgerChange = Omit<Parameters<typeof updateLedgerRpc>[1], "session_id">;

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
  autoMakefun: () => AutoMakefunSettings | undefined;
  setActionFeedback: (msg: string) => void;
  refreshSessionDirectory: () => Promise<boolean>;
}) {
  const [serverJobs, setServerJobs] = createSignal<JobRecord[] | null>(null);
  const [daemons, setDaemons] = createSignal<DaemonRecord[]>([]);
  const [daemonLogs, setDaemonLogs] = createSignal<{ id: string; lines: string[] } | null>(null);
  const [jobsLoading, setJobsLoading] = createSignal(false);
  const [jobsError, setJobsError] = createSignal("");
  const [serverAutomations, setServerAutomations] = createSignal<AutomationRecord[] | null>(null);
  const [autoLoading, setAutoLoading] = createSignal(false);
  const [autoError, setAutoError] = createSignal("");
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

  const jobs = createMemo<JobRecord[]>(() => {
    const rpcJobs = serverJobs();
    if (rpcJobs !== null) return rpcJobs;
    return fallbackJobsFromEvents(opts.activeEvents());
  });

  const automations = createMemo<AutomationRecord[]>(() => {
    const rpcAutos = serverAutomations();
    if (rpcAutos !== null) return rpcAutos;
    return fallbackAutomationsFromMakefun(opts.autoMakefun());
  });

  // The session object changes with every event; only another session is a reason to ask again.
  const sessionId = createMemo(() => opts.activeSession()?.session_id);
  const showsTab = (tab: WorkbenchTab) => opts.ready() && opts.inspectorOpen() && opts.inspectorTab() === tab;
  const showsJobs = createMemo(() => showsTab("jobs"));
  const showsAutomations = createMemo(() => showsTab("auto"));

  const jobsPoll = createPoll({
    load: () => {
      setJobsLoading(true);
      const session_id = sessionId();
      const workspace_id = opts.activeSession()?.workspaceId;
      return Promise.allSettled([
        opts.can("job.list") ? listJobsRpc(opts.client, { session_id, include_finished: true, limit: 50 }) : null,
        opts.can("daemon.list") ? listDaemonsRpc(opts.client, { session_id, workspace_id }) : null,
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

  const refreshAutomations = async () => {
    if (!opts.ready() || !opts.can("automation.list")) {
      setServerAutomations(null);
      setAutoError("");
      return;
    }
    setAutoLoading(true);
    try {
      const res = await listAutomationsRpc(opts.client);
      setServerAutomations(Array.isArray(res?.automations) ? res.automations : []);
      setAutoError("");
    } catch (err) {
      setAutoError(readError(err));
    } finally {
      setAutoLoading(false);
    }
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
  createEffect(() => {
    if (showsAutomations()) void refreshAutomations();
  });

  const cancelJob = (jobId: string) =>
    runBusy(`job:${jobId}`, async () => {
      const res = await opts.safeRpc(() => cancelJobRpc(opts.client, { job_id: jobId, session_id: sessionId() }));
      if (!res.ok) return;
      opts.setActionFeedback(`已发送停止信号给作业 ${jobId.slice(0, 12)}`);
      void refreshJobsAndDaemons();
    });

  const controlDaemon = (daemon: DaemonRecord, action: "start" | "stop" | "restart" | "logs") =>
    runBusy(`daemon:${daemon.daemon_id}:${action}`, async () => {
      const sid = sessionId();
      const res = await opts.safeRpc(() =>
        controlDaemonRpc(opts.client, {
          daemon_id: daemon.daemon_id,
          session_id: daemon.session_id ?? sid,
          workspace_id: daemon.workspace_id,
          action,
          tail_lines: action === "logs" ? 80 : undefined,
        }),
      );
      if (!res.ok) return;
      if (action !== "logs") {
        opts.setActionFeedback(`守护进程 ${daemon.daemon_id} 已执行 ${action}`);
        void refreshJobsAndDaemons();
      } else if (sessionId() === sid) {
        setDaemonLogs({ id: daemon.daemon_id, lines: res.value.lines ?? [] });
      }
    });

  /** One change of the notes of the open session; tells whether it is saved. */
  const updateLedger = async (name: string, change: LedgerChange, done: string) => {
    const session_id = sessionId();
    if (!session_id) return false;
    const res = await runBusy(name, () => opts.safeRpc(() => updateLedgerRpc(opts.client, { session_id, ...change })));
    if (!res?.ok) return false;
    opts.setActionFeedback(done);
    return true;
  };
  const addLedgerNote = (kind: string, content: string, is_pinned = false) =>
    updateLedger(
      "ledger:add",
      { action: "upsert", kind, status: "active", content: content.trim(), is_pinned },
      "已添加跨换窗账本记录",
    );

  const ledgerNoteActions = () =>
    opts.can("ledger.update")
      ? {
          disabled: busyAction() !== "",
          onUpdateStatus: (note_id: string, status: string) =>
            void updateLedger(`ledger:${note_id}`, { action: "upsert", note_id, status }, "账本状态已更新"),
          onDelete: (note_id: string) =>
            void updateLedger(`ledger:del:${note_id}`, { action: "delete", note_id }, "已删除账本记录"),
        }
      : undefined;

  const saveAutomation = async (input: AutomationInput) => {
    const res = await runBusy(`auto:save:${input.id ?? "new"}`, () =>
      opts.safeRpc(() => saveAutomationRpc(opts.client, input)),
    );
    if (!res?.ok) return false;
    opts.setActionFeedback(`自动化「${res.value.automation.name}」已保存`);
    void refreshAutomations();
    return true;
  };

  const deleteAutomation = (id: string) =>
    runBusy(`auto:del:${id}`, async () => {
      const res = await opts.safeRpc(() => deleteAutomationRpc(opts.client, id));
      if (!res.ok) return;
      opts.setActionFeedback("自动化模板已删除");
      void refreshAutomations();
    });

  const runAutomation = (id: string) =>
    runBusy(`auto:run:${id}`, async () => {
      const res = await opts.safeRpc(() => runAutomationRpc(opts.client, { id }));
      if (!res.ok) return;
      opts.setActionFeedback(`已触发自动化任务（会话 ${res.value.session_id.slice(0, 8)}）`);
      void opts.refreshSessionDirectory();
      void refreshAutomations();
    });

  return {
    diffFiles,
    totalDiffStats,
    jobs,
    daemons,
    daemonLogs,
    setDaemonLogs,
    jobsLoading,
    jobsError,
    automations,
    autoLoading,
    autoError,
    busyAction,
    refreshJobsAndDaemons,
    refreshAutomations,
    cancelJob,
    controlDaemon,
    addLedgerNote,
    ledgerNoteActions,
    saveAutomation,
    deleteAutomation,
    runAutomation,
  };
}
