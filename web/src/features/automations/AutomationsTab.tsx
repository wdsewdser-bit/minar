import { createSignal, Show } from "solid-js";
import { AutomationList, type AutomationViewProps, NEW } from "./AutomationList.tsx";

/** The list as a tab of the inspector. */
export function AutomationsTab(props: AutomationViewProps & { onOpenSettings: () => void }) {
  const [editing, setEditing] = createSignal("");
  return (
    <>
      <div class="sec-head">
        <span>定时自动化</span>
        <div class="settings-head-actions">
          <Show when={props.tasks.can("save")}>
            <button type="button" class="usage-link" onClick={() => setEditing((id) => (id === NEW ? "" : NEW))}>
              {editing() === NEW ? "收起" : "+ 新建"}
            </button>
          </Show>
          <button type="button" class="op-link" onClick={() => props.onOpenSettings()}>
            设置
          </button>
        </div>
      </div>
      <AutomationList {...props} editing={editing()} onEdit={setEditing} />
    </>
  );
}
