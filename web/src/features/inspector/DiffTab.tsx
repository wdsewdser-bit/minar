import { For, Show } from "solid-js";
import type { SessionView } from "../../types.ts";
import type { DiffFileSummary } from "../../workbenchTypes.ts";

/** The files the session changed, the lines of one of them, and what a revert can go back to. */
export function DiffTab(props: {
  files: DiffFileSummary[];
  active?: DiffFileSummary;
  onSelect: (path: string) => void;
  session: SessionView | null;
  /** Missing while there is no message to go back to. */
  onOpenRevertPreview?: () => void;
  revertPreviewAvailable: boolean;
}) {
  const revertState = () =>
    !props.revertPreviewAvailable ? "当前服务不支持" : props.session?.checkpoints.length ? "就绪" : "还没有检查点";
  return (
    <>
      <div class="sec-head">
        <span>BLAKE3 文件快照 ({props.files.length})</span>
        <Show when={props.onOpenRevertPreview}>
          <button type="button" class="usage-link warn" onClick={() => props.onOpenRevertPreview?.()}>
            三向回退预览
          </button>
        </Show>
      </div>

      <Show
        when={props.files.length > 0}
        fallback={
          <div class="panel-card">
            <div class="muted" style={{ "font-size": "12.5px" }}>
              当前会话尚未产生文件修改快照。助手使用 <code>edit</code> / <code>write</code>{" "}
              修改文件后，这里会自动展示变更列表与统一 Diff。
            </div>
          </div>
        }
      >
        <div class="panel-card file-list-card">
          <For each={props.files}>
            {(file) => (
              <button
                type="button"
                class={`file-row${props.active?.path === file.path ? " active" : ""}`}
                aria-current={props.active?.path === file.path ? "true" : undefined}
                onClick={() => props.onSelect(file.path)}
              >
                <span class="mono truncate" title={file.path}>
                  {file.path}
                </span>
                <span class="mono diff-stat">
                  <span class="diff-add-num">+{file.add}</span>
                  <span class="diff-del-num">-{file.del}</span>
                </span>
              </button>
            )}
          </For>
        </div>

        <Show when={props.active}>
          {(cur) => (
            <div class="diff-box mono">
              <div class="diff-head">
                <span class="truncate" title={cur().path}>
                  {cur().path}
                </span>
                <span>{cur().rev ? `rev ${cur().rev}` : (cur().status ?? "modified")}</span>
              </div>
              <Show
                when={cur().lines.length > 0}
                fallback={
                  <div class="diff-empty">
                    已记录变更（+{cur().add} / -{cur().del} 行）
                  </div>
                }
              >
                <div class="diff-lines">
                  <For each={cur().lines}>
                    {(line) => (
                      <div class={`diff-line ${line.kind}`}>
                        <span class="diff-ln">{line.lineNo}</span>
                        <span>{line.kind === "add" ? "+" : line.kind === "del" ? "-" : " "}</span>
                        <span>{line.text}</span>
                      </div>
                    )}
                  </For>
                  <Show when={cur().hiddenLines > 0}>
                    <div class="diff-empty">还有 {cur().hiddenLines} 行未显示</div>
                  </Show>
                </div>
              </Show>
            </div>
          )}
        </Show>
      </Show>

      <div class="panel-card">
        <div class="sec-head">
          <span>三向回退安全状态</span>
          <span class={`micro-badge${revertState() === "就绪" ? " ok" : ""}`}>{revertState()}</span>
        </div>
        <div class="kv-row">
          <span class="k">已密封检查点</span>
          <span class="v mono">{props.session?.checkpoints.length ?? 0}</span>
        </div>
        <div class="kv-row">
          <span class="k">最近检查点</span>
          <span class="v mono">{props.session?.checkpoints.at(-1)?.slice(0, 14) ?? "—"}</span>
        </div>
        <div class="kv-row">
          <span class="k">工作区路径</span>
          <span class="v mono truncate" title={props.session?.workspacePath ?? props.session?.workspaceId}>
            {props.session?.workspacePath ?? props.session?.workspaceId ?? "default"}
          </span>
        </div>
      </div>
    </>
  );
}
