import { createMemo, createUniqueId, type JSX, onCleanup, onMount, Show } from "solid-js";
import { Tabs } from "../../components/Choices.tsx";
import { Icon } from "../../components/Icon.tsx";
import { rich, t } from "../../i18n/translate.ts";
import type { SubagentItem } from "../../types.ts";
import { LedgerTasks } from "../ledger/LedgerTasks.tsx";
import { ledgerTaskActive } from "../ledger/ledgerGroups.ts";
import { buildLedgerModel } from "../ledger/ledgerView.ts";
import { ToolContentReader } from "../timeline/toolContext.ts";
import { ChildLog } from "./ChildLog.tsx";
import type { ChildTab } from "./childScroll.ts";
import { buildChildSessionView, type ChildSessionViewData, type ChildViewState } from "./childView.ts";
import { SubagentHead } from "./SubagentHead.tsx";
import { subagentDisplayState } from "./subagents.ts";

/** The state in the list wins: a resumed run can show there before the child session has its first event. */
function detailStatus(item: SubagentItem | undefined, data: ChildSessionViewData): string {
  if (item) return subagentDisplayState(item);
  if (!data.finished) return "running";
  return data.terminalStatus === "succeeded" ? "completed" : (data.terminalStatus ?? "failed");
}

/** One subagent in the side panel: who it is, and its records or its ledger. */
export function SubagentDetail(props: {
  view: ChildViewState;
  item?: SubagentItem;
  tab: ChildTab;
  now: number;
  onTab: (tab: ChildTab) => void;
  onScroll: () => void;
  showLatest: boolean;
  onLatest: () => void;
  /** Leads to the list when none is open below. */
  onShowAll?: () => void;
  readTool?: (sessionId: string, seq: string) => Promise<void>;
  readMessage?: (sessionId: string, messageId: string) => Promise<void>;
  footer: (running: boolean) => JSX.Element;
}) {
  const data = createMemo(() => buildChildSessionView(props.view.events));
  const status = () => detailStatus(props.item, data());
  const running = () => status() === "running";
  const ledger = createMemo(() =>
    buildLedgerModel([...data().earlier.flatMap((round) => round.notes), ...data().notes]),
  );
  const readMessage = () => props.readMessage && ((messageId: string) => props.readMessage!(props.view.id, messageId));
  const id = createUniqueId();
  let scroller!: HTMLDivElement;
  onMount(() => {
    scroller.addEventListener("scroll", props.onScroll, { passive: true });
    onCleanup(() => scroller.removeEventListener("scroll", props.onScroll));
  });
  const openLedger = () => {
    props.onTab("ledger");
    document.getElementById(id + "-ledger")?.focus({ preventScroll: true });
  };
  return (
    <>
      <div class="panel-sub child-session-head">
        <SubagentHead
          item={props.item}
          status={status()}
          unread={props.view.loading || !!props.view.error}
          loadingMore={props.view.loadingMore}
          modelLabel={data().modelLabel}
          thinking={props.item?.thinking ?? data().thinking}
          report={data().latestReport ?? props.item?.latest_report}
          openTask={ledger().open.find((card) => ledgerTaskActive(card.status))}
          now={props.now}
          onOpenLedger={openLedger}
        />
        <div class="agent-tabs-row">
          <Tabs
            label={t("Session of the subagent")}
            class="cs-tabs"
            options={["log", "ledger"]}
            value={props.tab}
            onChange={props.onTab}
            attrs={(name) => ({ id: `${id}-${name}`, "aria-controls": `${id}-${name}-panel` })}
          >
            {(name) =>
              name === "log" ? t("Conversation") : t("Ledger {n}", { n: ledger().open.length + ledger().closed.length })
            }
          </Tabs>
          <span class="spacer" />
          <Show when={props.onShowAll}>
            <button type="button" class="btn-ghost btn-sm agent-all" onClick={() => props.onShowAll?.()}>
              {t("All subagents")}
              <Icon name="chevron" size={13} />
            </button>
          </Show>
        </div>
      </div>
      <div class="panel-scroll agent-scroll" data-agent-scroll ref={scroller}>
        <Show when={!props.view.loading} fallback={<p class="muted">{t("Reading…")}</p>}>
          <Show
            when={!(props.view.error && !props.view.events.length)}
            fallback={<p role="alert">{props.view.error}</p>}
          >
            <Show when={props.view.error}>
              <p class="inline-alert" role="alert">
                {rich(
                  "The earlier part could not be read to the end ({error}). Below is what arrived. Press “Refresh” to try again.",
                  { error: props.view.error },
                )}
              </p>
            </Show>
            <div id={id + "-log-panel"} role="tabpanel" aria-labelledby={id + "-log"} hidden={props.tab !== "log"}>
              <ToolContentReader.Provider value={props.readTool}>
                <ChildLog data={data()} running={running()} readMessage={readMessage()} />
              </ToolContentReader.Provider>
            </div>
            <div
              id={id + "-ledger-panel"}
              role="tabpanel"
              aria-labelledby={id + "-ledger"}
              hidden={props.tab !== "ledger"}
            >
              <div class="cs-ledger ledger">
                <LedgerTasks
                  model={ledger()}
                  foldPrefix={"child-ledger:" + props.view.id}
                  emptyText={t("No entries in the ledger.")}
                />
              </div>
            </div>
          </Show>
        </Show>
      </div>
      <div class="panel-foot">
        <Show when={props.tab === "log" && props.showLatest}>
          <button type="button" class="btn-secondary btn-sm cs-latest" onClick={props.onLatest}>
            {t("↓ Latest")}
          </button>
        </Show>
        <span class="spacer" />
        {props.footer(running())}
      </div>
    </>
  );
}
