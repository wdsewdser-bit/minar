import { createSignal, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { SettingsCard } from "../../components/SettingsCard.tsx";
import { AutomationList, type AutomationViewProps, NEW } from "./AutomationList.tsx";

/** The list as a card of the settings page. */
export function AutomationsCard(props: AutomationViewProps) {
  const [editing, setEditing] = createSignal("");
  return (
    <SettingsCard
      title="定时自动化任务"
      sub="按定时计划或手动触发自动创建会话执行任务，支持独立工作目录、并发上限与模型覆盖。"
      aside={
        <div class="settings-head-actions">
          <button
            type="button"
            class="btn-secondary btn-sm"
            disabled={props.tasks.loading()}
            onClick={() => void props.tasks.refresh()}
          >
            {props.tasks.loading() ? "刷新中…" : "刷新"}
          </button>
          <Show when={props.tasks.can("save")}>
            <button type="button" class="btn-primary btn-sm" onClick={() => setEditing(NEW)}>
              <Icon name="plus" size={14} />
              <span>新建任务</span>
            </button>
          </Show>
        </div>
      }
    >
      <AutomationList {...props} editing={editing()} onEdit={setEditing} />
    </SettingsCard>
  );
}
