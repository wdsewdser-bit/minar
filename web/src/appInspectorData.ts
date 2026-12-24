import { createEffect, createMemo, createSignal, on, onCleanup } from "solid-js";
import type { SafeRpc } from "./appRpc.ts";
import { extractDiffFilesFromEvents } from "./diffFiles.ts";
import { createPoll } from "./poll.ts";
import { explainError } from "./providerCore.ts";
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
  supportsRpcMethod,
  updateLedgerRpc,
} from "./workbenchRpc.ts";
import type { AutomationInput, AutomationRecord, DaemonRecord, JobRecord, WorkbenchTab } from "./workbenchTypes.ts";

/** 读取失败的说明；服务端没有这个方法不算失败 / Why a read failed; a missing method is not a failure. */
const readError = (err: unknown) =>
  err instanceof RpcError && err.isCapabilityUnsupported
    ? ""
    : explainError(err instanceof Error ? err.message : String(err));

const JOBS_POLL_MS = 5000;

export function createInspectorData(opts: {
  client: HarnessRpcClient;
  safeRpc: SafeRpc;
  ready: () => boolean;
  inspectorOpen: () => boolean;
  inspectorTab: () => WorkbenchTab;
  activeSession: () => SessionView | null;
  activeEvents: () => DurableEvent[];
  advertisedMethods: () => string[];
  unsupportedMethods: () => Record<string, boolean>;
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
  const [busyAction, setBusyAction] = createSignal("");

  const hasJobList = createMemo(() =>
    supportsRpcMethod(opts.advertisedMethods(), opts.unsupportedMethods(), "job.list"),
  );
  const hasJobCancel = createMemo(() =>
    supportsRpcMethod(opts.advertisedMethods(), opts.unsupportedMethods(), "job.cancel"),
  );
  const hasDaemonList = createMemo(() =>
    supportsRpcMethod(opts.advertisedMethods(), opts.unsupportedMethods(), "daemon.list"),
  );
  const hasDaemonControl = createMemo(() =>
    supportsRpcMethod(opts.advertisedMethods(), opts.unsupportedMethods(), "daemon.control"),
  );
  const hasLedgerUpdate = createMemo(() =>
    supportsRpcMethod(opts.advertisedMethods(), opts.unsupportedMethods(), "ledger.update"),
  );
  const hasAutomationList = createMemo(() =>
    supportsRpcMethod(opts.advertisedMethods(), opts.unsupportedMethods(), "automation.list"),
  );
  const hasAutomationSave = createMemo(() =>
    supportsRpcMethod(opts.advertisedMethods(), opts.unsupportedMethods(), "automation.save"),
  );
  const hasAutomationDelete = createMemo(() =>
    supportsRpcMethod(opts.advertisedMethods(), opts.unsupportedMethods(), "automation.delete"),
  );
  const hasAutomationRun = createMemo(() =>
    supportsRpcMethod(opts.advertisedMethods(), opts.unsupportedMethods(), "automation.run"),
  );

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
        hasJobList() ? listJobsRpc(opts.client, { session_id, include_finished: true, limit: 50 }) : null,
        hasDaemonList() ? listDaemonsRpc(opts.client, { session_id, workspace_id }) : null,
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
    if (!opts.ready() || !hasAutomationList()) {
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
      () => [showsJobs(), sessionId(), hasJobList(), hasDaemonList()] as const,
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

  const cancelJob = async (jobId: string) => {
    if (!hasJobCancel() || busyAction()) return;
    setBusyAction(`job:${jobId}`);
    try {
      const res = await opts.safeRpc(() =>
        cancelJobRpc(opts.client, { job_id: jobId, session_id: opts.activeSession()?.session_id }),
      );
      if (res.ok) {
        opts.setActionFeedback(`已发送停止信号给作业 ${jobId.slice(0, 12)}`);
        void refreshJobsAndDaemons();
      }
    } finally {
      setBusyAction("");
    }
  };

  const controlDaemon = async (daemon: DaemonRecord, action: "start" | "stop" | "restart" | "logs") => {
    if (!hasDaemonControl() || busyAction()) return;
    const sid = opts.activeSession()?.session_id;
    setBusyAction(`daemon:${daemon.daemon_id}:${action}`);
    try {
      const res = await opts.safeRpc(() =>
        controlDaemonRpc(opts.client, {
          daemon_id: daemon.daemon_id,
          session_id: daemon.session_id ?? opts.activeSession()?.session_id,
          workspace_id: daemon.workspace_id,
          action,
          tail_lines: action === "logs" ? 80 : undefined,
        }),
      );
      if (res.ok) {
        if (action === "logs") {
          if (opts.activeSession()?.session_id === sid)
            setDaemonLogs({ id: daemon.daemon_id, lines: res.value.lines ?? [] });
        } else {
          opts.setActionFeedback(`守护进程 ${daemon.daemon_id} 已执行 ${action}`);
          void refreshJobsAndDaemons();
        }
      }
    } finally {
      setBusyAction("");
    }
  };

  const addLedgerNote = async (kind: string, content: string, isPinned = false) => {
    const sid = opts.activeSession()?.session_id;
    const trimmed = content.trim();
    if (!sid || !trimmed || !hasLedgerUpdate() || busyAction()) return false;
    setBusyAction("ledger:add");
    try {
      const res = await opts.safeRpc(() =>
        updateLedgerRpc(opts.client, {
          session_id: sid,
          action: "upsert",
          kind,
          status: "active",
          content: trimmed,
          is_pinned: isPinned,
        }),
      );
      if (res.ok) {
        opts.setActionFeedback("已添加跨换窗账本记录");
        return true;
      }
      return false;
    } finally {
      setBusyAction("");
    }
  };

  const updateLedgerNoteStatus = async (noteId: string, status: string) => {
    const sid = opts.activeSession()?.session_id;
    if (!sid || !hasLedgerUpdate() || busyAction()) return;
    setBusyAction(`ledger:${noteId}`);
    try {
      const res = await opts.safeRpc(() =>
        updateLedgerRpc(opts.client, {
          session_id: sid,
          action: "upsert",
          note_id: noteId,
          status,
        }),
      );
      if (res.ok) opts.setActionFeedback("账本状态已更新");
    } finally {
      setBusyAction("");
    }
  };

  const deleteLedgerNote = async (noteId: string) => {
    const sid = opts.activeSession()?.session_id;
    if (!sid || !hasLedgerUpdate() || busyAction()) return;
    setBusyAction(`ledger:del:${noteId}`);
    try {
      const res = await opts.safeRpc(() =>
        updateLedgerRpc(opts.client, {
          session_id: sid,
          action: "delete",
          note_id: noteId,
        }),
      );
      if (res.ok) opts.setActionFeedback("已删除账本记录");
    } finally {
      setBusyAction("");
    }
  };

  const ledgerNoteActions = () =>
    hasLedgerUpdate()
      ? {
          disabled: busyAction() !== "",
          onUpdateStatus: (id: string, status: string) => void updateLedgerNoteStatus(id, status),
          onDelete: (id: string) => void deleteLedgerNote(id),
        }
      : undefined;

  const saveAutomation = async (input: AutomationInput) => {
    if (!hasAutomationSave() || busyAction()) return false;
    setBusyAction(`auto:save:${input.id ?? "new"}`);
    try {
      const res = await opts.safeRpc(() => saveAutomationRpc(opts.client, input));
      if (res.ok) {
        opts.setActionFeedback(`自动化「${res.value.automation.name}」已保存`);
        void refreshAutomations();
        return true;
      }
      return false;
    } finally {
      setBusyAction("");
    }
  };

  const deleteAutomation = async (id: string) => {
    if (!hasAutomationDelete() || busyAction()) return;
    setBusyAction(`auto:del:${id}`);
    try {
      const res = await opts.safeRpc(() => deleteAutomationRpc(opts.client, id));
      if (res.ok) {
        opts.setActionFeedback("自动化模板已删除");
        void refreshAutomations();
      }
    } finally {
      setBusyAction("");
    }
  };

  const runAutomation = async (id: string) => {
    if (!hasAutomationRun() || busyAction()) return;
    setBusyAction(`auto:run:${id}`);
    try {
      const res = await opts.safeRpc(() => runAutomationRpc(opts.client, { id }));
      if (res.ok) {
        opts.setActionFeedback(`已触发自动化任务（会话 ${res.value.session_id.slice(0, 8)}）`);
        void opts.refreshSessionDirectory();
        void refreshAutomations();
      }
    } finally {
      setBusyAction("");
    }
  };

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
    capabilities: {
      jobList: hasJobList,
      jobCancel: hasJobCancel,
      daemonList: hasDaemonList,
      daemonControl: hasDaemonControl,
      ledgerUpdate: hasLedgerUpdate,
      automationList: hasAutomationList,
      automationSave: hasAutomationSave,
      automationDelete: hasAutomationDelete,
      automationRun: hasAutomationRun,
    },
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
