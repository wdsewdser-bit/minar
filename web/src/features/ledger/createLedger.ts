import { createEffect, createSignal, type Setter } from "solid-js";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { SafeRpc } from "../../rpc/safeRpc.ts";
import type { SessionView } from "../../types.ts";
import { towerAutoLoad } from "./towerAutoLoad.ts";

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
  // The session whose ledger read failed, with its connection; a plain variable so the effect below does not
  // track it.
  let towerFailed: { sessionId: string; connection: unknown } | undefined;
  const refreshTower = async () => {
    const s = activeSession();
    if (!s || towerBusy()) return;
    setTowerBusy(true);
    const connection = client.initResult;
    try {
      const res = await safeRpc(async () => {
        const sessionId = s.session_id;
        const result = await client.call("session.get", { session_id: sessionId, include: "tower" });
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
  // Fetch a read-only tower snapshot when the ledger opens.
  createEffect(() => {
    const open = ledgerOpen();
    const s = activeSession();
    // The busy flag resetting reruns this effect; a failed session is not re-read, or the request and its notice
    // repeat forever.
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

export interface TowerSnapshot {
  sessionId: string;
  revision: string;
  raw: unknown;
  text: string;
}
