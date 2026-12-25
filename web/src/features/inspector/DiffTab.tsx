import { For, Show } from "solid-js";
import { count, t } from "../../i18n/translate.ts";
import type { SessionView } from "../../types.ts";
import type { DiffFileSummary } from "./types.ts";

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
  const ready = () => props.revertPreviewAvailable && !!props.session?.checkpoints.length;
  const revertState = () =>
    ready() ? t("Ready") : props.revertPreviewAvailable ? t("No checkpoint yet") : t("Not supported by this server");
  return (
    <>
      <div class="sec-head">
        <span>{t("Changed files ({total})", { total: props.files.length })}</span>
        <Show when={props.onOpenRevertPreview}>
          <button type="button" class="usage-link warn" onClick={() => props.onOpenRevertPreview?.()}>
            {t("See what going back changes")}
          </button>
        </Show>
      </div>

      <Show
        when={props.files.length > 0}
        fallback={
          <div class="panel-card">
            <div class="muted" style={{ "font-size": "12.5px" }}>
              {t(
                "No files changed in this session yet. When the assistant changes files, each file and its changed lines are listed here.",
              )}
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
                    {t("Recorded changes (+{added} / -{removed} lines)", { added: cur().add, removed: cur().del })}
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
                    <div class="diff-empty">
                      {count(cur().hiddenLines, "{n} more line not shown", "{n} more lines not shown")}
                    </div>
                  </Show>
                </div>
              </Show>
            </div>
          )}
        </Show>
      </Show>

      <div class="panel-card">
        <div class="sec-head">
          <span>{t("Go back")}</span>
          <span class={`micro-badge${ready() ? " ok" : ""}`}>{revertState()}</span>
        </div>
        <div class="kv-row">
          <span class="k">{t("Checkpoint")}</span>
          <span class="v mono">{props.session?.checkpoints.length ?? 0}</span>
        </div>
        <div class="kv-row">
          <span class="k">{t("Latest checkpoint")}</span>
          <span class="v mono">{props.session?.checkpoints.at(-1)?.slice(0, 14) ?? "—"}</span>
        </div>
        <div class="kv-row">
          <span class="k">{t("Workspace path")}</span>
          <span class="v mono truncate" title={props.session?.workspacePath ?? props.session?.workspaceId}>
            {props.session?.workspacePath ?? props.session?.workspaceId ?? "default"}
          </span>
        </div>
      </div>
    </>
  );
}
