import { createEffect, createSignal, type Setter } from "solid-js";
import type { SafeRpc } from "./appRpc.ts";
import { towerAutoLoad } from "./interactionCore.ts";
import type { TowerSnapshot } from "./Ledger.tsx";
import type { HarnessRpcClient } from "./rpc.tsx";
import type { SessionView } from "./types.ts";

export function createLedgerReader({
  client,
  safeRpc,
  activeSession,
  ready,
  ledgerOpen,
  setSubagentCountsBySession,
}: {
  client: HarnessRpcClient;
  safeRpc: SafeRpc;
  activeSession: () => SessionView | null;
  ready: () => boolean;
  ledgerOpen: () => boolean;
  setSubagentCountsBySession: Setter<Record<string, number>>;
}) {
  const [tower, setTower] = createSignal<TowerSnapshot | null>(null);
  const [towerBusy, setTowerBusy] = createSignal(false);
  // 账本读失败的会话记在这里（连同当时的连接）；不用 signal，免得被下面的 effect 追踪。
  // The session whose ledger read failed, with its connection; a plain variable so the effect below does not track it.
  let towerFailed: { sessionId: string; connection: unknown } | undefined;
  const refreshTower = async () => {
    const s = activeSession();
    if (!s || towerBusy()) return;
    setTowerBusy(true);
    const connection = client.initResult;
    try {
      const res = await safeRpc(async () => {
        const sessionId = s.session_id;
        const result = await client.call<{
          summary?: { subagent_count?: number };
          tower_summary: unknown;
          view_revision: string;
        }>("session.get", { session_id: sessionId, include: "tower" });
        if (typeof result.summary?.subagent_count === "number") {
          setSubagentCountsBySession((prev) => ({ ...prev, [sessionId]: result.summary!.subagent_count! }));
        }
        setTower({
          sessionId,
          revision: result.view_revision,
          raw: result.tower_summary,
          text: JSON.stringify(result.tower_summary, null, 2),
        });
      });
      towerFailed = res.ok ? undefined : { sessionId: s.session_id, connection };
    } finally {
      setTowerBusy(false);
    }
  };
  // 打开账本时若还没有当前会话的快照，自动读一次（只读）/ Fetch a read-only tower snapshot when the ledger opens.
  createEffect(() => {
    const open = ledgerOpen();
    const s = activeSession();
    // 读失败后忙碌标志复位会让这里重跑；失败过的会话不再自动重读，否则请求和提示会无限重复。
    // The busy flag resetting reruns this effect; a failed session is not re-read, or the request and its notice repeat forever.
    if (
      towerAutoLoad({
        open,
        ready: ready(),
        sessionId: s?.session_id,
        loadedSessionId: tower()?.sessionId,
        failed: towerFailed,
        connection: client.initResult,
      })
    )
      void refreshTower();
  });

  return { tower, towerBusy, refreshTower };
}
