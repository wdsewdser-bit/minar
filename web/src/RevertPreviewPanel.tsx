import { For, Show } from "solid-js";
import type { RevertPreview } from "./revertPreviewCore.ts";

export function RevertPreviewPanel(props: { plan: RevertPreview; stale: boolean }) {
  return (
    <section aria-label="回退预览">
      <p>
        <strong>回退范围 · 序号 {props.plan.target_through_seq}</strong>
      </p>
      <Show when={props.stale}>
        <p class="inline-alert">会话已变化，请重新预览。</p>
      </Show>
      <Show when={props.plan.mode !== "files_only"}>
        <p>
          上下文移出 {props.plan.context_messages_removed} 条、恢复 {props.plan.context_messages_restored}{" "}
          条消息。历史记录不会被删除。
        </p>
      </Show>
      <Show when={props.plan.mode !== "context_only"}>
        <p>
          计划变更 {props.plan.path_count} 个文件，冲突 {props.plan.conflict_count} 个。
        </p>
        <Show when={props.plan.paths.length > 0}>
          <ul>
            <For each={props.plan.paths}>
              {(path) => (
                <li>
                  {path.action === "remove" ? "移除" : "恢复"} <code>{path.path}</code>
                </li>
              )}
            </For>
          </ul>
        </Show>
        <Show when={props.plan.conflict_count > 0}>
          <p class="inline-alert">存在冲突。请先解决冲突并重新预览，或改为仅回退上下文。</p>
          <ul>
            <For each={props.plan.conflicts}>
              {(conflict) => (
                <li>
                  <code>{conflict.path}</code>：{conflict.reason}
                </li>
              )}
            </For>
          </ul>
        </Show>
        <Show
          when={
            props.plan.path_count !== props.plan.paths.length ||
            props.plan.conflict_count !== props.plan.conflicts.length
          }
        >
          <p class="inline-alert">清单过长，未完整显示。请选择更近的回退目标。</p>
        </Show>
      </Show>
      <p class="muted">预览不会修改文件或对话，也不会停止后台作业。确认后服务端会再次核对。</p>
    </section>
  );
}
