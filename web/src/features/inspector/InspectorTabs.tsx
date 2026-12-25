import { Show } from "solid-js";
import { Tabs } from "../../components/Choices.tsx";
import { Icon } from "../../components/Icon.tsx";
import { shortcut } from "../../lib/shortcut.ts";
import type { WorkbenchTab } from "./types.ts";

const TABS: Record<WorkbenchTab, string> = {
  diff: "变更",
  context: "上下文",
  jobs: "作业",
  agents: "子代理",
  ledger: "账本",
  auto: "自动化",
};
const TAB_IDS = Object.keys(TABS) as WorkbenchTab[];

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
      <Tabs
        label="检查器标签"
        class="insp-tabs"
        optionClass="insp-tab"
        onClass="active"
        options={TAB_IDS}
        value={props.active}
        onChange={props.onTab}
        attrs={(id) => ({
          id: `insp-tab-${id}`,
          "aria-controls": "insp-panel",
          "data-insp-tab": id,
          title: count(id) > 0 ? `${TABS[id]} ${count(id)}` : undefined,
        })}
      >
        {(id) => (
          <span class="insp-tab-label">
            {TABS[id]}
            <Show when={count(id) > 0}>
              <span class="tab-cnt mono">{count(id) > 99 ? "99+" : count(id)}</span>
            </Show>
          </span>
        )}
      </Tabs>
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
