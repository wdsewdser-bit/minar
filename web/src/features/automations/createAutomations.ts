import { createEffect, createMemo, createSignal, on } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { createBusy } from "../../lib/busy.ts";
import { type Can, readError } from "../../rpc/can.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { SafeRpc } from "../../rpc/safeRpc.ts";
import type { AutomationInput, AutomationRecord } from "../../rpc/wire.ts";
import { displayAutomationName } from "./automationName.ts";

export type Automations = ReturnType<typeof createAutomations>;

/** The scheduled tasks of the server. The settings page and the inspector show the same ones. */
export function createAutomations(opts: {
  client: HarnessRpcClient;
  safeRpc: SafeRpc;
  ready: () => boolean;
  /** Its tab shows how many tasks are switched on, whichever tab is open. */
  inspectorOpen: () => boolean;
  can: Can;
  feedback: (message: string) => void;
  /** A run creates a session. */
  onRun: () => void;
}) {
  const [items, setItems] = createSignal<AutomationRecord[]>([]);
  const [loading, setLoading] = createSignal(false);
  const [error, setError] = createSignal("");
  const { busy, runBusy } = createBusy();
  const available = createMemo(() => opts.ready() && opts.can("automation.list"));

  let asked = 0;
  const refresh = async () => {
    if (!available()) return;
    const request = ++asked;
    const apply = (change: () => void) => {
      // A slower answer to an earlier question must not bring old rows back.
      if (request !== asked) return;
      change();
      setLoading(false);
    };
    setLoading(true);
    await opts.client.call("automation.list").then(
      ({ automations }) =>
        apply(() => {
          setItems(automations);
          setError("");
        }),
      (err) => apply(() => setError(readError(err))),
    );
  };

  /** Reads the list, unless that is already happening: the inspector and the tab that it opens with both ask. */
  const load = () => {
    if (!loading()) void refresh();
  };
  createEffect(
    on(
      () => opts.inspectorOpen() && available(),
      (needed) => needed && load(),
    ),
  );

  /** Tells whether the task is saved. */
  const save = async (input: AutomationInput) => {
    const res = await runBusy(`save:${input.id ?? "new"}`, () =>
      opts.safeRpc(() => opts.client.mutate("automation.save", { automation: input })),
    );
    if (!res?.ok) return false;
    opts.feedback(t("The task “{name}” is saved", { name: displayAutomationName(res.value.automation) }));
    void refresh();
    return true;
  };

  const remove = (id: string) =>
    runBusy(`delete:${id}`, async () => {
      const res = await opts.safeRpc(() => opts.client.mutate("automation.delete", { id }));
      if (!res.ok) return;
      opts.feedback(t("The task is deleted"));
      void refresh();
    });

  const run = (id: string) =>
    runBusy(`run:${id}`, async () => {
      const res = await opts.safeRpc(() => opts.client.mutate("automation.run", { id }));
      if (!res.ok) return;
      opts.feedback(t("The task has started (session {id})", { id: res.value.session_id.slice(0, 8) }));
      opts.onRun();
      void refresh();
    });

  return {
    /** The server has the list and the page is connected. */
    available,
    items,
    enabledCount: () => items().filter((task) => task.enabled).length,
    loading,
    error,
    /** The running action and its task, for example "run:a1" or "save:new". */
    busy,
    can: (action: "save" | "delete" | "run") => opts.can(`automation.${action}`),
    load,
    /** Reads the list again, also after a change that a running read may have missed. */
    refresh,
    save,
    remove,
    run,
  };
}
