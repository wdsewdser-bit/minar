import { For, Show } from "solid-js";
import { Icon } from "../components/Icon.tsx";
import { Sheet } from "../components/Sheet.tsx";
import { SessionControls } from "../features/composer/SessionControls.tsx";
import { QuotaDetails } from "../features/usage/QuotaDetails.tsx";
import { connectionLabel } from "../lib/labels.ts";
import { useApp } from "./context.ts";
import { SessionNav } from "./SessionNav.tsx";
import { StopButton } from "./StopButton.tsx";
import { titleDetails } from "./titleDetails.tsx";

/** What a phone shows in sheets: the sessions, the controls of the open one, and the quotas. */
export function Sheets() {
  const app = useApp();
  const {
    activeSession,
    controls,
    ledgerCount,
    openInspectorTab,
    openSubagentList,
    quotaProps,
    setSheet,
    sheet,
    state,
    subagents,
  } = app;
  return (
    <>
      <Show when={sheet() === "sessions"}>
        <Sheet title="会话" onClose={() => setSheet(null)}>
          <SessionNav />
        </Sheet>
      </Show>
      <Show when={sheet() === "controls"}>
        <Sheet title="会话选项" onClose={() => setSheet(null)}>
          <SessionControls layout="sheet" {...controls} />
          <div class="sheet-row">
            <span class="sheet-k">当前回合</span>
            <div class="sheet-v">
              <StopButton class="touch" />
            </div>
          </div>
          <Show when={subagents.subagentCount() > 0}>
            <button
              type="button"
              class="sheet-row link"
              onClick={() => {
                setSheet(null);
                openSubagentList();
              }}
            >
              <span class="sheet-k">子代理</span>
              <span class="sheet-v muted">
                {subagents.runningSubagents()} 个运行中 · 共 {subagents.subagentCount()} 个{" "}
                <Icon name="chevron" size={15} />
              </span>
            </button>
          </Show>
          <button
            type="button"
            class="sheet-row link"
            onClick={() => {
              setSheet(null);
              openInspectorTab("ledger");
            }}
          >
            <span class="sheet-k">账本</span>
            <span class="sheet-v muted">
              {ledgerCount()} 项 <Icon name="chevron" size={15} />
            </span>
          </button>
          <button type="button" class="sheet-row link" onClick={() => setSheet("quota")}>
            <span class="sheet-k">额度与缓存</span>
            <span class="sheet-v muted">
              {connectionLabel(state().connection.status)} <Icon name="chevron" size={15} />
            </span>
          </button>
          <Show when={activeSession()}>
            <details class="sheet-details">
              <summary>会话详情</summary>
              <div class="quota-details">
                <For each={titleDetails(app)}>
                  {([k, v]) => (
                    <div class="kv">
                      <span>{k}</span>
                      <b class="kv-v wrap">{v}</b>
                    </div>
                  )}
                </For>
              </div>
            </details>
          </Show>
        </Sheet>
      </Show>
      <Show when={sheet() === "quota"}>
        <Sheet title="额度与缓存" onBack={() => setSheet("controls")} onClose={() => setSheet(null)}>
          <QuotaDetails {...quotaProps()} />
        </Sheet>
      </Show>
    </>
  );
}
