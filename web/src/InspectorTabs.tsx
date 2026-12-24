import { For, Show } from "solid-js";
import { shortcut } from "./shortcut.ts";
import { Icon } from "./ui.tsx";
import type { WorkbenchTab } from "./workbenchTypes.ts";

const TABS: ReadonlyArray<{ id: WorkbenchTab; label: string }> = [
  { id: "diff", label: "变更" },
  { id: "context", label: "上下文" },
  { id: "jobs", label: "作业" },
  { id: "agents", label: "子代理" },
  { id: "ledger", label: "账本" },
  { id: "auto", label: "自动化" },
];

export interface InspectorTabsProps {
  active: WorkbenchTab;
  /** Zero or missing shows no number. */
  counts: Partial<Record<WorkbenchTab, number>>;
  onTab: (tab: WorkbenchTab) => void;
  onClose: () => void;
}

/** Inspector header. Counts hang on the label's corner and take no width, so large numbers cannot push a tab out of reach. */
export function InspectorTabs(props: InspectorTabsProps) {
  const count = (id: WorkbenchTab) => props.counts[id] ?? 0;
  return (
    <div class="insp-head">
      <div class="insp-tabs" role="tablist" aria-label="检查器标签">
        <For each={TABS}>
          {(tab) => (
            <button
              type="button"
              role="tab"
              data-insp-tab={tab.id}
              aria-selected={props.active === tab.id}
              class={`insp-tab${props.active === tab.id ? " active" : ""}`}
              title={count(tab.id) > 0 ? `${tab.label} ${count(tab.id)}` : undefined}
              onClick={() => props.onTab(tab.id)}
            >
              <span class="insp-tab-label">
                {tab.label}
                <Show when={count(tab.id) > 0}>
                  <span class="tab-cnt mono">{count(tab.id) > 99 ? "99+" : count(tab.id)}</span>
                </Show>
              </span>
            </button>
          )}
        </For>
      </div>
      <button
        type="button"
        class="icon-btn insp-close"
        aria-label="收起检查器"
        title={`收起检查器 (${shortcut("Ctrl+J")})`}
        onClick={props.onClose}
      >
        <Icon name="close" size={15} />
      </button>
    </div>
  );
}
